//! The OpenAI-compatible client used by the harness.
//!
//! [`OpenAiClient`] connects to an OpenAI-compatible agent service (configured
//! via [`ClientConfig`]), holds the registry of tools the harness has exposed,
//! and drives the standard OpenAI tool-calling loop:
//!
//! ```text
//! send messages (+ tool definitions)
//!   -> model returns tool_calls
//!   -> execute each registered tool
//!   -> send tool results back as `tool` messages
//!   -> repeat until the model returns plain content
//! ```
//!
//! The loop is intentionally small and explicit so the parallel / background /
//! cancellation behaviour of individual tools stays visible and testable.

use crate::api::{ChatCompletionRequest, ChatCompletionResponse, FunctionCall, Message, ToolCall, ToolDefinition};
use crate::arguments::ArgumentsOutcome;
use crate::config::ClientConfig;
use crate::stream::CompletionStream;
use crate::tools::{CallerContext, ManagedTool, Tool, ToolError, ToolMetaStore, ToolRegistry, ToolWire};
use std::sync::{Arc, Mutex};

use futures::future::join_all;
use serde_json::Value;

/// Expand `${VAR}` references from the process environment.
///
/// A provider's `api_key` is normally written as a reference, so the secret lives in the
/// environment rather than in `models-settings.yml` — the same contract `mcp-servers.yml` gives a
/// header. An unknown variable expands to the empty string, which then reads as "no key", and an
/// unterminated `${` is literal text rather than a failure.
fn expand_env(text: &str) -> String {
    expand_with(text, |name| std::env::var(name).ok())
}

/// [`expand_env`] against an arbitrary lookup, so the parsing is testable without touching the
/// process environment (which is global, and therefore unsafe to mutate from a parallel test).
fn expand_with(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                if let Some(found) = lookup(&after[..end]) {
                    out.push_str(&found);
                }
                rest = &after[end + 1..];
            }
            None => {
                // An unterminated reference is literal text, not a variable.
                out.push_str(&rest[start..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Errors that can occur while driving the client against the agent.
#[derive(Debug)]
pub enum ClientError {
    /// The HTTP round trip failed (connection, timeout, non-2xx, …).
    Http(reqwest::Error),

    /// The response body could not be parsed as an OpenAI completion.
    Json(serde_json::Error),

    /// The agent returned no choices at all.
    EmptyResponse(String),

    /// The request exceeded the model's context window (HTTP 400 with an
    /// overflow-style body). Recognised so the compaction engine can treat it as
    /// a context-overflow recovery trigger.
    ContextOverflow(u16, String),

    /// No registered tool matched a tool call the agent requested.
    UnknownTool(String),

    /// A registered tool panicked or returned an error that was surfaced.
    Tool(ToolError),

    /// The agent requested tool calls but the harness registered none.
    NoToolsAvailable,

    /// The agent returned a non-2xx status with a body.
    AgentStatus(u16, String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Http(e) => write!(f, "http error: {e}"),
            ClientError::Json(e) => write!(f, "json parse error: {e}"),
            ClientError::EmptyResponse(id) => write!(f, "agent returned no choices (completion {id})"),
            ClientError::ContextOverflow(status, body) => {
                write!(f, "context length exceeded ({status}): {body}")
            }
            ClientError::UnknownTool(name) => write!(f, "unknown tool requested by agent: {name}"),
            ClientError::Tool(e) => write!(f, "{e}"),
            ClientError::NoToolsAvailable => write!(f, "agent requested tool calls but no tools are registered"),
            ClientError::AgentStatus(status, body) => write!(f, "agent responded with {status}: {body}"),
        }
    }
}

impl ClientError {
    /// Whether this failure is worth another attempt: **the request never got a complete answer**
    /// (`harness_client::retry`, and the schedule the harness retries it on).
    ///
    /// A connection that could not be made, a timeout, a request that died in transport — the
    /// operator's `http error: error sending request for url (…)` — and a response body that
    /// **stopped mid-flight**: the provider's headers arrived, then the socket died or the body was
    /// cut short, which reqwest reports as `error decoding response body` (`is_decode`; `is_body` is
    /// reqwest's sibling for a body error raised elsewhere). That is the same event to the operator
    /// as a refused socket — the model never finished answering — so it gets the same retry.
    ///
    /// **An answer is not retried.** A status is the provider *answering*, and repeating
    /// the request gets the same answer: 500 included, because a server-side error is the provider
    /// telling us it is broken and a turn that waited for it for ever would hide that, while a 401, a
    /// 404, a 400 (the context-overflow path included, which compacts and retries on its own terms)
    /// are the same class.
    ///
    /// The line between "the body stopped" and "the body was wrong" is drawn by **who parses it**:
    /// this client reads the bytes itself and parses them with `serde_json` (a malformed *answer* is
    /// [`ClientError::Json`], never a reqwest decode error), so within this crate `is_decode` can
    /// only mean the bytes never arrived whole. A request that cannot even be built (`is_builder`) is
    /// a caller bug and is still not retried.
    ///
    /// The rule, in one line: **no complete answer, try again; an answer, report it.**
    pub fn is_retryable(&self) -> bool {
        match self {
            ClientError::Http(err) => {
                !err.is_builder() && (err.is_connect() || err.is_timeout() || err.is_request() || err.is_body() || err.is_decode())
            }
            // Everything else is an answer (or the harness's own refusal).
            _ => false,
        }
    }
}

impl std::error::Error for ClientError {}

/// Signal phrases an OpenAI-compatible endpoint returns in a 400 body when the
/// request is too large for the model's context window.
///
/// The list has to cover the servers the harness actually talks to, not just the
/// OpenAI wording: llama.cpp rejects an over-limit prompt with
/// `request (N tokens) exceeds the available context size (M tokens), try increasing it` (or
/// `input (N tokens) is larger than the max context size (M tokens). skipping`) and the
/// machine-readable type `exceed_context_size_error`. Miss the phrase and a full context is
/// reported as a generic 400 — which is exactly how a session that should have compacted instead
/// "breaks" on the provider's error.
const OVERFLOW_PATTERNS: &[&str] = &[
    "maximum context length",
    "context length",
    "too many tokens",
    "context exceeded",
    "token limit exceeded",
    "exceeds the available context size",
    "larger than the max context size",
    "exceed_context_size",
];

/// How long a stop lets a running tool batch finish on its own before its calls are
/// aborted.
///
/// A stop resolves a question the turn was waiting on (producing an `ASK_ABORTED` result
/// worth keeping) and unwinds tools that were already returning, so the batch is given a
/// moment to do that; anything still running after it — a command that may never return —
/// is aborted, and the turn ends stopped.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// Whether an HTTP error response should be treated as a context overflow:
/// a 400 whose body contains an overflow signal phrase.
pub(crate) fn is_context_overflow_status(status: u16, body: &str) -> bool {
    status == 400 && OVERFLOW_PATTERNS.iter().any(|p| body.to_ascii_lowercase().contains(p))
}

impl ClientError {
    /// Whether this error is a context-overflow (`400`) rejection.
    pub fn is_context_overflow(&self) -> bool {
        matches!(self, ClientError::ContextOverflow(..))
    }
}

impl From<reqwest::Error> for ClientError {
    fn from(e: reqwest::Error) -> Self {
        ClientError::Http(e)
    }
}

impl From<serde_json::Error> for ClientError {
    fn from(e: serde_json::Error) -> Self {
        ClientError::Json(e)
    }
}

/// A client for one OpenAI-compatible **provider** that also hosts the harness's tools.
///
/// It carries no model: a provider serves many models and the harness has no default, so every
/// request names the model it runs ([`OpenAiClient::chat_completion_with`] and friends take one).
///
/// The **tool registry is shared**, not owned: one deployment builds one registry and every
/// provider's client borrows it ([`OpenAiClient::with_shared_registry`]), so the tools are
/// registered once and a session reaches the same toolset whichever provider it runs on.
pub struct OpenAiClient {
    base_url: String,
    /// The API key, or a `${ENV_VAR}` reference expanded when a request is built.
    api_key: Option<String>,
    http: reqwest::Client,
    registry: Arc<Mutex<ToolRegistry>>,
    /// Result metadata the tools record while they run, keyed by call id (see
    /// [`harness_tools::ToolMetaStore`]): presentation for the browser, never model input.
    tool_meta: ToolMetaStore,
}

impl OpenAiClient {
    /// Build a client for the provider at `base_url` (the whole API root, e.g.
    /// `http://127.0.0.1:1234/v1`) with its own, empty tool registry.
    pub fn new(base_url: impl Into<String>) -> Self {
        OpenAiClient {
            base_url: base_url.into(),
            api_key: None,
            http: reqwest::Client::new(),
            registry: Arc::new(Mutex::new(ToolRegistry::new())),
            tool_meta: ToolMetaStore::new(),
        }
    }

    /// The same client, authenticating with `api_key` (a literal or a `${ENV_VAR}` reference,
    /// expanded when a request is built).
    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = api_key.filter(|key| !key.trim().is_empty());
        self
    }

    /// Build a client that **shares** `registry` with every other provider's client.
    ///
    /// This is what makes a multi-provider deployment one toolset: `harness-core` registers the
    /// harness's tools into a single registry and hands it to each provider client it builds, so a
    /// session sees the same tools whether it runs on the local llama.cpp or a remote API.
    pub fn with_shared_registry(mut self, registry: Arc<Mutex<ToolRegistry>>) -> Self {
        self.registry = registry;
        self
    }

    /// Build a client from a [`ClientConfig`] (an endpoint + optional key).
    pub fn from_config(config: &ClientConfig) -> Self {
        OpenAiClient::new(config.base_url()).with_api_key(config.api_key.clone())
    }

    /// Register a tool so the model can discover and call it.
    /// Take the **result metadata** a tool recorded for `call_id`, if any.
    ///
    /// The orchestrator calls this once per result, right where it folds the tool message into the
    /// session, and carries it alongside the content so the browser can render it (the applied
    /// diff of an edit, say). Taking removes it: a call has one result.
    pub fn take_tool_meta(&self, call_id: &str) -> Option<serde_json::Value> {
        self.tool_meta.take(call_id)
    }

    /// Register a tool so the model can discover and call it.
    pub fn register(&self, tool: Tool) -> Result<(), String> {
        let name = tool.name().to_string();
        let mut registry = self.registry.lock().expect("tool registry poisoned");
        let result = registry.register(tool);
        if result.is_ok() {
            harness_log::info("harness-client", format!("registered tool '{name}'"));
        }
        result
    }

    /// Remove a tool so the model stops seeing it.
    ///
    /// Returns whether it was registered. Used by the MCP bridge when a server withdraws a tool
    /// (a `tools/list` change) or is given up on, and by nothing else: the harness's own tools
    /// are registered once at boot.
    pub fn unregister(&self, name: &str) -> bool {
        let mut registry = self.registry.lock().expect("tool registry poisoned");
        let removed = registry.unregister(name).is_some();
        if removed {
            harness_log::info("harness-client", format!("unregistered tool '{name}'"));
        }
        removed
    }

    /// The OpenAI tool definitions for everything currently registered.
    pub fn registered_tools(&self) -> Vec<ToolDefinition> {
        let registry = self.registry.lock().expect("tool registry poisoned");
        registry.iter().map(ToolWire::to_tool_definition).collect()
    }

    /// The tools' section of the system prompt: one short line per registered tool that
    /// declares one (see `harness_tools::TOOL_PROMPT_PREFIX`), or `None` when none does.
    ///
    /// This is the prose half of the tool contract: the schemas say *how* to call a tool,
    /// these lines say *when* to prefer it over the shell equivalent.
    pub fn tool_system_prompt(&self) -> Option<String> {
        self.tool_system_prompt_where(|_| true)
    }

    /// The same, limited to the tools `keep` accepts: what a session that is offered only part of
    /// the registry must be told (a line for a tool the request does not carry is an instruction to
    /// call something that is not there).
    pub fn tool_system_prompt_where(&self, keep: impl Fn(&str) -> bool) -> Option<String> {
        self.registry.lock().expect("tool registry poisoned").system_prompt_section_where(keep)
    }

    /// The names of the registered tools, in registration order.
    pub fn tool_names(&self) -> Vec<String> {
        self.registry.lock().expect("tool registry poisoned").names()
    }

    /// The full request root this client posts to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The tool registry this client shares with every other provider's client.
    ///
    /// `harness-core` keeps this handle so a provider client built later (the operator added a
    /// provider while the harness was running) starts with the same tools already registered.
    pub fn shared_registry(&self) -> Arc<Mutex<ToolRegistry>> {
        Arc::clone(&self.registry)
    }

    /// The `GET /models` endpoint of the provider this client talks to.
    pub fn models_url(&self) -> String {
        format!("{}/models", self.base_url.trim_end_matches('/'))
    }

    /// Fetch this provider's model registry (`GET /models`), as the raw JSON body.
    ///
    /// This is the provider's own directory of what it serves, which the harness mirrors into
    /// the model picker. It is a *convenience*: the caller treats any failure as "no registry",
    /// never as a reason to refuse a turn. The request carries the provider's key, so it goes
    /// through this transport rather than a bare `reqwest` call, and it is bounded by a short
    /// timeout because a picker must never hang on a slow provider.
    pub async fn fetch_models(&self) -> Result<serde_json::Value, ClientError> {
        let mut request = self.http.get(self.models_url()).timeout(std::time::Duration::from_secs(5));
        if let Some(auth) = self.auth_header() {
            request = request.header("authorization", auth);
        }
        let resp = request.send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(ClientError::AgentStatus(status.as_u16(), text));
        }
        Ok(serde_json::from_str::<serde_json::Value>(&text)?)
    }

    /// The `Authorization` header value for one request, or `None` when the provider is open.
    ///
    /// The configured key is expanded here — at request time, not at startup — so a rotated
    /// environment variable takes effect on the next request, and a `${VAR}` that is unset reads
    /// as "no key" rather than as a literal header.
    fn auth_header(&self) -> Option<String> {
        let key = self.api_key.as_deref()?;
        let expanded = expand_env(key);
        let expanded = expanded.trim();
        if expanded.is_empty() { None } else { Some(format!("Bearer {expanded}")) }
    }

    /// Send one chat-completion request for `model`.
    ///
    /// `tools` defaults to the registered tools when `None`. Returns the model's
    /// raw, non-streaming response. The model is **required**: a provider serves many and the
    /// harness keeps no default, so a request that names none is a caller bug, not a fallback.
    pub async fn chat_completion(
        &self,
        messages: &[Message],
        tools: Option<Vec<ToolDefinition>>,
        model: &str,
    ) -> Result<ChatCompletionResponse, ClientError> {
        self.chat_completion_with(messages, tools, None, model).await
    }

    /// [`OpenAiClient::chat_completion`] with an explicit generation budget.
    ///
    /// Compaction's summarization call is the caller: it needs the policy's `max_tokens` on the
    /// wire. That budget does not belong to the agent loop's ordinary requests, so it stays opt-in
    /// here.
    pub async fn chat_completion_with(
        &self,
        messages: &[Message],
        tools: Option<Vec<ToolDefinition>>,
        max_tokens: Option<u64>,
        model: &str,
    ) -> Result<ChatCompletionResponse, ClientError> {
        let resolved_tools = match tools {
            Some(t) => Some(t),
            None => {
                let defs = self.registered_tools();
                if defs.is_empty() { None } else { Some(defs) }
            }
        };

        let mut body = ChatCompletionRequest::new(model.to_string(), wire_messages(messages), resolved_tools);
        body.max_tokens = max_tokens;
        harness_log::debug("harness-client", "sending chat-completion request");
        let mut request = self.http.post(format!("{}/chat/completions", self.base_url.trim_end_matches('/')));
        if let Some(auth) = self.auth_header() {
            request = request.header("authorization", auth);
        }
        let resp = request.json(&body).send().await?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            let err = if is_context_overflow_status(status.as_u16(), &text) {
                ClientError::ContextOverflow(status.as_u16(), text.clone())
            } else {
                ClientError::AgentStatus(status.as_u16(), text.clone())
            };
            harness_log::error("harness-client", format!("{err}"));
            return Err(err);
        }
        Ok(serde_json::from_str::<ChatCompletionResponse>(&text)?)
    }

    /// [`OpenAiClient::chat_completion_with`] on the harness's retry schedule
    /// ([`crate::retry`]: 5 s, 10 s, 20 s, then a minute each time, for ever).
    ///
    /// For a caller that is **not a turn** and so has no stop to poll — the goal monitor's decision,
    /// and compaction's summarizer. A turn keeps using [`crate::retry::retry_request`] itself, inside
    /// its own `select!`, so a **Stop** cancels a wait instead of being noticed after it.
    ///
    /// This is deliberately not the *only* place a request is retried: the rule lives in
    /// [`crate::retry`], and this is the shape a synchronous caller can reach.
    pub async fn chat_completion_with_retrying(
        &self,
        messages: &[Message],
        tools: Option<Vec<ToolDefinition>>,
        max_tokens: Option<u64>,
        model: &str,
        schedule: crate::retry::RetrySchedule,
    ) -> Result<ChatCompletionResponse, ClientError> {
        crate::retry::retry_request(
            schedule,
            || self.chat_completion_with(messages, tools.clone(), max_tokens, model),
            |err, attempt, delay| {
                harness_log::warn("harness-client", crate::retry::retry_note(err, attempt, delay));
            },
        )
        .await
    }

    /// Stream a chat-completion request for `model`, decoding the Server-Sent-Events response
    /// into a [`CompletionStream`].
    ///
    /// `tools` defaults to the registered tools when `None`. The loop drives this
    /// stream and forwards each [`StreamChunk`](crate::stream::StreamChunk) to the
    /// front end, so thinking and normal content render live.
    pub async fn stream_completion(
        &self,
        messages: &[Message],
        tools: Option<Vec<ToolDefinition>>,
        model: &str,
    ) -> Result<CompletionStream, ClientError> {
        self.stream_with_model(messages, tools, model).await
    }

    /// Like [`stream_completion`] but named for the request it makes.
    ///
    /// The model is the *session's*, not the client's: one client is one provider, and which of
    /// its models a request runs is decided per turn by whoever drives that session.
    pub async fn stream_with_model(
        &self,
        messages: &[Message],
        tools: Option<Vec<ToolDefinition>>,
        model: &str,
    ) -> Result<CompletionStream, ClientError> {
        self.stream_with_model_and_budget(messages, tools, None, model).await
    }

    /// [`OpenAiClient::stream_with_model`] with an explicit generation budget.
    ///
    /// Compaction's summarization call is the caller: the policy gives it a `max_tokens`, and
    /// streaming it is what lets the operator watch the checkpoint being written. The agent loop
    /// keeps the plain variant (it has no budget of its own).
    pub async fn stream_with_model_and_budget(
        &self,
        messages: &[Message],
        tools: Option<Vec<ToolDefinition>>,
        max_tokens: Option<u64>,
        model: &str,
    ) -> Result<CompletionStream, ClientError> {
        let resolved_tools = match tools {
            Some(t) => Some(t),
            None => {
                let defs = self.registered_tools();
                if defs.is_empty() { None } else { Some(defs) }
            }
        };
        CompletionStream::connect(
            &self.http,
            &self.base_url,
            self.auth_header(),
            model,
            &wire_messages(messages),
            resolved_tools,
            max_tokens,
        )
        .await
    }

    /// Run the tool-calling loop against the agent for `model`, starting from a single user
    /// message, and return the assistant's final text.
    ///
    /// Tool calls in this loop carry a human caller context (this entry point models
    /// a direct human turn). For a goal-scoped autonomous turn use [`OpenAiClient::drive`].
    pub async fn run_agent(&self, user_message: &str, model: &str) -> Result<String, ClientError> {
        self.run_agent_with_caller(user_message, CallerContext::human(), model).await
    }

    /// Like [`OpenAiClient::run_agent`] but with an explicit [`CallerContext`]. A
    /// standalone caller can attach a workspace root this way, because the tools resolve
    /// their base directory from the caller's workspace (set through the workspace API),
    /// not from a process-global root.
    pub async fn run_agent_with_caller(&self, user_message: &str, caller: CallerContext, model: &str) -> Result<String, ClientError> {
        let mut messages = vec![Message::user(user_message)];
        self.drive(&mut messages, caller, model).await
    }

    /// Run the tool-calling loop for a pre-built message list. Used by tests and
    /// by [`OpenAiClient::run_agent`].
    ///
    /// `caller` is the [`CallerContext`] applied to every tool call this turn (the
    /// authority/origin scope). `run_agent` passes a human context; the orchestrator
    /// sets the goal-scoped context for an autonomous turn. `model` names the model
    /// every request of the loop runs.
    pub async fn drive(&self, messages: &mut Vec<Message>, caller: CallerContext, model: &str) -> Result<String, ClientError> {
        loop {
            let response = self.chat_completion(&*messages, None, model).await?;

            let choice = response.choices.first().ok_or_else(|| ClientError::EmptyResponse(response.id.clone()))?;
            let assistant = choice.message.clone();

            match assistant.tool_calls() {
                Some(calls) => {
                    // Make the arguments valid JSON before they enter the conversation: the agent
                    // server validates these strings when the transcript is sent back, and one it
                    // rejects breaks every later turn of the session (see `crate::arguments`).
                    // The outcomes also drive the feedback the model gets back, so a malformed call
                    // is corrected in the conversation rather than silently repeated.
                    let mut calls = calls.to_vec();
                    let outcomes = crate::arguments::normalize_tool_calls(&mut calls);
                    let malformed = outcomes.iter().filter(|outcome| outcome.is_malformed()).count();
                    if malformed > 0 {
                        harness_log::warn("harness-client", format!("repaired or refused {malformed} malformed tool-call argument string(s) from the agent"));
                    }
                    // Record the assistant turn that requested the calls.
                    messages.push(Message::assistant_tool_calls(calls.clone()));
                    let results = self.execute_tool_calls_with_feedback(&calls, &outcomes, &caller).await?;
                    for (call_id, content) in results {
                        messages.push(Message::tool_result(&call_id, content));
                    }
                    continue;
                }
                None => {
                    let text = assistant.text().unwrap_or("").to_string();
                    messages.push(Message::assistant(assistant.content));
                    return Ok(text);
                }
            }
        }
    }

    /// Execute a batch of tool calls and return `(call_id, content)` pairs.
    ///
    /// `caller` is the [`CallerContext`] for every call in this batch; it is
    /// forwarded to each handler's [`ToolContext::caller`] so goal-scoped and
    /// origin authority checks can run inside the handler.
    ///
    /// Each call is spawned as a [`ManagedTool`](crate::tools::ManagedTool) and
    /// they are joined together, so tools that opt into `parallel` run
    /// concurrently. Errors are surfaced as tool-content text (the OpenAI
    /// convention) rather than aborting the whole loop.
    pub async fn execute_tool_calls(&self, calls: &[ToolCall], caller: &CallerContext) -> Result<Vec<(String, String)>, ClientError> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        // Build the managed tasks while holding the registry lock, then release
        // the lock *before* awaiting the join so this future stays `Send` (a
        // `MutexGuard` across the await would tie the async state machine to one
        // thread). The lock is held in a tight inner scope.
        let managed = self.spawn_managed(calls, caller)?;
        let outcomes = join_all(managed).await;
        let mut results = Vec::with_capacity(calls.len());
        for (call, outcome) in calls.iter().zip(outcomes) {
            let content = match outcome {
                Ok(content) => content,
                Err(err) => err.as_content(),
            };
            results.push((call.id.clone(), content));
        }
        Ok(results)
    }

    /// Execute a batch of tool calls, letting the caller's stop signal end them.
    ///
    /// Same contract as [`execute_tool_calls`], plus the stop signal: while the batch
    /// runs, `stop` is polled, and when it fires every call still running is
    /// [`abort`](crate::tools::ManagedTool::abort)ed — the cooperative flag flips, the
    /// cancel watch fires, and the spawned task is aborted, which is what tears down a
    /// command the `bash` tool is running. The second half of the returned pair says a
    /// stop was seen, so the caller can finish the turn as *stopped* instead of looping
    /// into another round.
    ///
    /// Without it a **Stop** could not be honoured until the tool returned on its own:
    /// the drive loop only polls the stop signal while streaming the model, so a long
    /// (or never-ending) command left the turn running and the session busy, which looked
    /// exactly like "Stop does nothing".
    ///
    /// A stop is not applied blindly: it first *releases* anything waiting on the user (the
    /// question tool returns `ASK_ABORTED`, which is a tool result the conversation keeps),
    /// so the batch gets [`STOP_GRACE`] to unwind on its own — with its results — before
    /// its calls are aborted.
    pub async fn execute_tool_calls_until_stopped(
        &self,
        calls: &[ToolCall],
        caller: &CallerContext,
        stop: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    ) -> Result<(Vec<(String, String)>, bool), ClientError> {
        if calls.is_empty() {
            return Ok((Vec::new(), false));
        }
        let mut managed = self.spawn_managed(calls, caller)?;
        // `&mut ManagedTool` is itself a future, so the handles stay in hand (and can be
        // aborted) while the join is pending; joining the same handles again is safe,
        // because awaiting a `ManagedTool` never stops the task behind it.
        let (outcomes, stopped) = tokio::select! {
            outcomes = join_all(managed.iter_mut()) => (outcomes, false),
            _ = stop.recv() => {
                match tokio::time::timeout(STOP_GRACE, join_all(managed.iter_mut())).await {
                    // It unwound on its own: keep what it produced (a released question's
                    // `ASK_ABORTED`), and report that the turn is stopping.
                    Ok(outcomes) => (outcomes, true),
                    Err(_) => {
                        for tool in &managed {
                            tool.abort();
                        }
                        // An aborted call produces no result.
                        (Vec::new(), true)
                    }
                }
            }
        };
        let mut results = Vec::with_capacity(outcomes.len());
        for (call, outcome) in calls.iter().zip(outcomes) {
            let content = match outcome {
                Ok(content) => content,
                Err(err) => err.as_content(),
            };
            results.push((call.id.clone(), content));
        }
        Ok((results, stopped))
    }

    /// Execute a batch of tool calls whose arguments were already normalized, telling the model
    /// about any the model got wrong.
    ///
    /// `calls` and `outcomes` are index-aligned, and `calls` is the same batch the caller stores
    /// in the assistant message. A call whose arguments could not be repaired is **not run** — a
    /// half-written command must not execute — and its result is
    /// [`unrepairable_arguments_error`](crate::arguments::unrepairable_arguments_error). A call
    /// whose arguments were repaired runs with the repaired text and its result carries
    /// [`REPAIRED_ARGUMENTS_NOTICE`](crate::arguments::REPAIRED_ARGUMENTS_NOTICE), so the model
    /// learns its output was malformed instead of repeating the same escaping mistake.
    pub async fn execute_tool_calls_with_feedback(
        &self,
        calls: &[ToolCall],
        outcomes: &[ArgumentsOutcome],
        caller: &CallerContext,
    ) -> Result<Vec<(String, String)>, ClientError> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let runnable = runnable_calls(calls, outcomes);
        let run_results = if runnable.is_empty() { Vec::new() } else { self.execute_tool_calls(&runnable, caller).await? };
        Ok(merge_batch_results(calls, outcomes, run_results))
    }

    /// [`execute_tool_calls_with_feedback`](Self::execute_tool_calls_with_feedback) with the
    /// caller's stop signal: refused calls produce their result immediately, and only the calls
    /// that actually run are handed to the cancellable batch.
    pub async fn execute_tool_calls_until_stopped_with_feedback(
        &self,
        calls: &[ToolCall],
        outcomes: &[ArgumentsOutcome],
        caller: &CallerContext,
        stop: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    ) -> Result<(Vec<(String, String)>, bool), ClientError> {
        if calls.is_empty() {
            return Ok((Vec::new(), false));
        }
        let runnable = runnable_calls(calls, outcomes);
        let (run_results, stopped) = if runnable.is_empty() {
            (Vec::new(), false)
        } else {
            self.execute_tool_calls_until_stopped(&runnable, caller, stop).await?
        };
        Ok((merge_batch_results(calls, outcomes, run_results), stopped))
    }

    /// Spawn a [`ManagedTool`](crate::tools::ManagedTool) per call. This is a
    /// plain (non-async) function so the registry lock is released when it
    /// returns — it never has to cross an await, keeping the caller's future
    /// `Send`.
    fn spawn_managed(&self, calls: &[ToolCall], caller: &CallerContext) -> Result<Vec<ManagedTool>, ClientError> {
        let registry = self.registry.lock().expect("tool registry poisoned");
        // Parse each call's arguments up front so a bad payload is a single,
        // clear error rather than a confusing per-call failure.
        let mut managed = Vec::with_capacity(calls.len());
        for call in calls {
            let tool = registry.get(&call.function.name).ok_or_else(|| {
                let name = call.function.name.clone();
                harness_log::error("harness-client", format!("unknown tool requested by agent: {name}"));
                ClientError::UnknownTool(name)
            })?;
            managed.push(tool.spawn_tracked(
                call.id.clone(),
                parse_arguments(&call.function),
                caller.clone(),
                self.tool_meta.clone(),
            ));
        }
        Ok(managed)
    }
}

/// Parse a tool call's JSON arguments, falling back to an empty object when the
/// model omits, truncates, or mis-formats them.
///
/// A malformed payload is repaired first (see [`crate::arguments`]): the agent server validates
/// these strings when they are sent back, and a request carrying one the server rejects fails
/// outright, so the fallback is not just a convenience — it is what keeps a bad call from
/// breaking the turn.
fn parse_arguments(function: &FunctionCall) -> Value {
    let repaired = crate::arguments::sanitize_tool_call_arguments(&function.arguments);
    serde_json::from_str::<Value>(&repaired).ok().filter(Value::is_object).unwrap_or_else(|| Value::Object(Default::default()))
}

/// The messages to put on the wire for one request, with every assistant tool call's arguments
/// made valid JSON.
///
/// This runs on the outgoing path deliberately: a conversation whose stored log already holds a
/// malformed arguments string (a session poisoned before the repair existed) is healed here,
/// without a migration. Repair never invents structure, so a payload that cannot be recovered is
/// emptied rather than guessed at.
fn wire_messages(messages: &[Message]) -> Vec<Message> {
    let mut outgoing = messages.to_vec();
    let repaired = crate::arguments::normalize_messages(&mut outgoing);
    if repaired > 0 {
        harness_log::warn(
            "harness-client",
            format!("repaired {repaired} malformed tool-call argument string(s) before sending the request"),
        );
    }
    // A transcript whose tool call was never answered — the log a restart, a Stop or a crash leaves
    // behind — is refused by a strict provider for every later turn. Pair it here, on the way out,
    // so the conversation heals instead of staying bricked.
    let paired = crate::arguments::pair_tool_calls(&mut outgoing);
    if paired > 0 {
        harness_log::warn(
            "harness-client",
            format!("added {paired} result(s) for tool call(s) the transcript never finished; the provider requires every call to be answered"),
        );
    }
    outgoing
}

/// The subset of a batch that may run: everything whose arguments were not emptied.
fn runnable_calls(calls: &[ToolCall], outcomes: &[ArgumentsOutcome]) -> Vec<ToolCall> {
    calls
        .iter()
        .zip(outcomes)
        .filter(|(_, outcome)| **outcome != ArgumentsOutcome::Emptied)
        .map(|(call, _)| call.clone())
        .collect()
}

/// Rebuild the full, original-order result list after a batch ran: the executed results merge
/// back into their positions, a refused call contributes its error without having run, and a
/// repaired call's result is annotated so the model knows its JSON was malformed.
fn merge_batch_results(calls: &[ToolCall], outcomes: &[ArgumentsOutcome], run_results: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut merged: Vec<Option<(String, String)>> = vec![None; calls.len()];
    let mut ran = run_results.into_iter();
    for (index, (call, outcome)) in calls.iter().zip(outcomes).enumerate() {
        match outcome {
            ArgumentsOutcome::Emptied => {
                merged[index] = Some((call.id.clone(), crate::arguments::unrepairable_arguments_error(&call.function.name)));
            }
            ArgumentsOutcome::Repaired | ArgumentsOutcome::Valid => {
                if let Some((id, content)) = ran.next() {
                    let content = if *outcome == ArgumentsOutcome::Repaired {
                        format!("{content}{}", crate::arguments::REPAIRED_ARGUMENTS_NOTICE)
                    } else {
                        content
                    };
                    merged[index] = Some((id, content));
                }
            }
        }
    }
    merged.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolOptions;

    /// A minimal object argument schema for the test tools.
    fn echo_schema() -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    fn noop_tool() -> Tool {
        Tool::builder("noop", None, echo_schema())
            .options(ToolOptions::default())
            .handler(std::sync::Arc::new(|_ctx, _args| Box::pin(async move { Ok("value".to_string()) })))
    }

    #[test]
    fn register_and_expose_tools() {
        let client = OpenAiClient::new("http://127.0.0.1:1234/v1");
        assert!(client.register(noop_tool()).is_ok());
        assert_eq!(client.tool_names(), vec!["noop".to_string()]);
        assert_eq!(client.register(noop_tool()).unwrap_err(), "a tool named 'noop' is already registered");
    }

    #[tokio::test]
    async fn a_tool_can_report_result_metadata_and_the_client_collects_it() {
        // Presentation metadata (the applied diff of an edit, say) travels beside the result, keyed
        // by call id — never as part of the model-facing text.
        let client = OpenAiClient::new("http://127.0.0.1:1234/v1");
        client
            .register(
                Tool::builder("edit", None, echo_schema())
                    .options(ToolOptions::default())
                    .handler(std::sync::Arc::new(|ctx, _args| {
                        Box::pin(async move {
                            ctx.set_meta(serde_json::json!({ "diffs": [{ "path": "a.txt", "oldText": "one", "newText": "two" }] }));
                            Ok("The file a.txt has been updated successfully.".to_string())
                        })
                    })),
            )
            .expect("register");
        let calls = vec![ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "edit".into(), arguments: "{}".into() },
        }];
        let outcomes = vec![ArgumentsOutcome::Valid];
        let results = client
            .execute_tool_calls_with_feedback(&calls, &outcomes, &CallerContext::human_session("s1"))
            .await
            .expect("execute");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, "The file a.txt has been updated successfully.", "the model-facing text is untouched");

        let meta = client.take_tool_meta("call-1").expect("the metadata was collected");
        assert_eq!(meta["diffs"][0]["newText"], serde_json::json!("two"));
        // Taking removes it: a call has one result and one card.
        assert!(client.take_tool_meta("call-1").is_none());
    }

    #[test]
    fn from_config_uses_base_url() {
        let cfg = ClientConfig::new("http://127.0.0.1:5555/v1");
        let client = OpenAiClient::from_config(&cfg);
        assert_eq!(client.base_url(), "http://127.0.0.1:5555/v1");
    }

    #[test]
    fn expand_env_reads_references_and_leaves_the_rest_alone() {
        let lookup = |name: &str| (name == "KEY").then(|| "secret".to_string());
        assert_eq!(expand_with("${KEY}", lookup), "secret");
        // Everything around a reference is kept, verbatim.
        assert_eq!(expand_with("Bearer ${KEY}!", lookup), "Bearer secret!");
        // An unknown name expands to nothing; an unclosed reference is literal text.
        assert_eq!(expand_with("${MISSING}", lookup), "");
        assert_eq!(expand_with("${UNCLOSED", lookup), "${UNCLOSED");
        assert_eq!(expand_with("plain", lookup), "plain");
    }

    #[test]
    fn a_key_reference_is_expanded_and_sent_as_a_bearer_token() {
        // A literal key is sent as written…
        let literal = OpenAiClient::new("http://x/v1").with_api_key(Some("sk-literal".into()));
        assert_eq!(literal.auth_header().as_deref(), Some("Bearer sk-literal"));

        // …and a reference is resolved from the environment, at request time rather than at
        // startup, so a rotated variable takes effect without rebuilding the client.
        let expected = std::env::var("PATH").expect("the test environment has PATH");
        let referenced = OpenAiClient::new("http://x/v1").with_api_key(Some("${PATH}".into()));
        assert_eq!(referenced.auth_header(), Some(format!("Bearer {expected}")));

        // No key, a blank key, and an unset reference all leave the request unauthenticated —
        // never a literal `Bearer ${...}` header.
        assert_eq!(OpenAiClient::new("http://x/v1").auth_header(), None);
        assert_eq!(OpenAiClient::new("http://x/v1").with_api_key(Some("   ".into())).auth_header(), None);
        assert_eq!(
            OpenAiClient::new("http://x/v1").with_api_key(Some("${HARNESS_KEY_THAT_IS_NOT_SET}".into())).auth_header(),
            None
        );
    }

    #[test]
    fn provider_clients_share_one_registry_and_each_keeps_its_own_endpoint() {
        // One registry, two providers: a tool registered once is visible to both, which is what
        // makes a multi-provider deployment a single toolset rather than N.
        let first = OpenAiClient::new("http://127.0.0.1:1234/v1");
        let shared = first.shared_registry();
        first.register(noop_tool()).expect("register");
        let second = OpenAiClient::new("https://api.example.com/v1").with_shared_registry(shared);
        assert_eq!(second.tool_names(), vec!["noop".to_string()]);

        // Each client derives its endpoints from its own provider's base URL.
        assert_eq!(first.models_url(), "http://127.0.0.1:1234/v1/models");
        assert_eq!(second.models_url(), "https://api.example.com/v1/models");
    }

    #[test]
    fn parse_arguments_falls_back_to_empty_object() {
        assert!(parse_arguments(&FunctionCall { name: "t".into(), arguments: "{}".into() }).is_object());
        assert!(parse_arguments(&FunctionCall { name: "t".into(), arguments: "".into() }).is_object());
        assert!(parse_arguments(&FunctionCall { name: "t".into(), arguments: "not json".into() }).is_object());
        // A truncated payload is not guessed at: the tool sees an empty object and reports its
        // missing arguments.
        assert_eq!(parse_arguments(&FunctionCall { name: "t".into(), arguments: "{\"path\":\"a".into() }), Value::Object(Default::default()));
        // An escaping-only defect is repaired, so the model's real command still runs.
        let repaired = parse_arguments(&FunctionCall { name: "t".into(), arguments: "{\"command\":\"ls \\\nmore\"}".into() });
        assert_eq!(repaired["command"], Value::String("ls \\\nmore".into()));
    }

    #[test]
    fn wire_messages_replaces_a_poisoned_call_without_mutating_the_caller() {
        // A log written before the repair existed still holds a malformed string; the outgoing
        // path must heal it, because the agent server rejects the request otherwise.
        let bad = "{\"command\":\"cd /a && \\\nexport B=1\"}";
        let messages = vec![
            Message::assistant_tool_calls(vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall { name: "bash".into(), arguments: bad.into() },
            }]),
            Message::tool_result("c1", "ok"),
        ];
        let outgoing = wire_messages(&messages);
        let sent = &outgoing[0].tool_calls.as_ref().unwrap()[0].function.arguments;
        assert!(crate::arguments::is_valid_object(sent), "sent arguments must be valid JSON: {sent}");
        assert_eq!(messages[0].tool_calls.as_ref().unwrap()[0].function.arguments, bad, "the caller's messages are not mutated");
    }

    #[test]
    fn wire_messages_pairs_a_tool_call_the_log_never_finished() {
        // The restart/crash shape: the assistant's tool call reached the log, its result never did.
        // A strict provider refuses that whole transcript ("An assistant message with
        // 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'"), which
        // left a real session unusable for every turn after it came back. The outgoing path answers
        // the call instead, without touching what the log says happened.
        let messages = vec![
            Message::user("continue"),
            Message::assistant_tool_calls(vec![ToolCall {
                id: "call-bash".into(),
                kind: "function".into(),
                function: FunctionCall { name: "bash".into(), arguments: "{}".into() },
            }]),
        ];
        let outgoing = wire_messages(&messages);
        assert_eq!(outgoing.len(), 3, "the unanswered call gets a result");
        assert_eq!(outgoing[2].role, "tool");
        assert_eq!(outgoing[2].tool_call_id.as_deref(), Some("call-bash"));
        assert!(
            outgoing[2].content.as_deref().unwrap_or("").contains("before this tool call finished"),
            "the model is told the call did not finish: {:?}",
            outgoing[2].content
        );
        // The caller's transcript is untouched: the log keeps exactly what happened.
        assert_eq!(messages.len(), 2);

        // A transcript that is already paired goes out byte for byte.
        let paired = vec![
            Message::user("go"),
            Message::assistant_tool_calls(vec![ToolCall {
                id: "c".into(),
                kind: "function".into(),
                function: FunctionCall { name: "bash".into(), arguments: "{}".into() },
            }]),
            Message::tool_result("c", "ok"),
        ];
        assert_eq!(wire_messages(&paired), paired);
    }

    #[tokio::test]
    async fn an_unrepairable_call_is_refused_and_the_model_is_told() {
        // The model must not only be kept correct on the wire, it must be *told* it got the JSON
        // wrong — otherwise it writes the same broken call again. A call whose payload cannot be
        // repaired is refused outright: a half-written command must never execute.
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let client = OpenAiClient::new("http://127.0.0.1:1234/v1");
        let observed = ran.clone();
        client
            .register(
                Tool::builder("bash", None, echo_schema())
                    .options(ToolOptions::default())
                    .handler(std::sync::Arc::new(move |_ctx, _args| {
                        observed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Box::pin(async move { Ok("should never run".to_string()) })
                    })),
            )
            .unwrap();

        let mut calls = vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "bash".into(), arguments: "{\"command\":\"cd /a && find . -name \\\"*_test.go".into() },
        }];
        let outcomes = crate::arguments::normalize_tool_calls(&mut calls);
        assert_eq!(outcomes, vec![ArgumentsOutcome::Emptied]);

        let results = client.execute_tool_calls_with_feedback(&calls, &outcomes, &CallerContext::human()).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "c1");
        assert_eq!(results[0].1, crate::arguments::unrepairable_arguments_error("bash"));
        assert!(results[0].1.contains("could not be repaired"), "{}", results[0].1);
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "a refused call must not execute");
    }

    #[tokio::test]
    async fn a_repaired_call_runs_and_its_result_carries_the_notice() {
        let client = OpenAiClient::new("http://127.0.0.1:1234/v1");
        client
            .register(
                Tool::builder("echo", None, echo_schema())
                    .options(ToolOptions::default())
                    .handler(std::sync::Arc::new(|_ctx, args| {
                        Box::pin(async move { Ok(format!("ran with {:?}", args["command"])) })
                    })),
            )
            .unwrap();

        let mut calls = vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "echo".into(), arguments: "{\"command\":\"ls \\\nmore\"}".into() },
        }];
        let outcomes = crate::arguments::normalize_tool_calls(&mut calls);
        assert_eq!(outcomes, vec![ArgumentsOutcome::Repaired]);

        let results = client.execute_tool_calls_with_feedback(&calls, &outcomes, &CallerContext::human()).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].1.starts_with("ran with"), "the repaired call still ran: {}", results[0].1);
        assert!(
            results[0].1.ends_with(crate::arguments::REPAIRED_ARGUMENTS_NOTICE),
            "the model is told its arguments were malformed: {}",
            results[0].1
        );
    }

    #[tokio::test]
    async fn a_refused_call_does_not_desync_the_batch_it_shares_with_a_runnable_one() {
        // A batch mixes outcomes: the runnable call runs and its result keeps its position, the
        // refused one contributes its error. The results stay index-aligned with the calls, which
        // is what the transcript pairing (call id -> tool result) depends on.
        let client = OpenAiClient::new("http://127.0.0.1:1234/v1");
        client
            .register(
                Tool::builder("echo", None, echo_schema())
                    .options(ToolOptions::default())
                    .handler(std::sync::Arc::new(|_ctx, _args| Box::pin(async move { Ok("ok".to_string()) }))),
            )
            .unwrap();
        let mut calls = vec![
            ToolCall { id: "bad".into(), kind: "function".into(), function: FunctionCall { name: "echo".into(), arguments: "{\"x\":".into() } },
            ToolCall { id: "good".into(), kind: "function".into(), function: FunctionCall { name: "echo".into(), arguments: "{}".into() } },
        ];
        let outcomes = crate::arguments::normalize_tool_calls(&mut calls);
        let results = client.execute_tool_calls_with_feedback(&calls, &outcomes, &CallerContext::human()).await.unwrap();
        assert_eq!(results[0].0, "bad");
        assert!(results[0].1.contains("could not be repaired"), "{}", results[0].1);
        assert_eq!(results[1], ("good".to_string(), "ok".to_string()));
    }

    #[tokio::test]
    async fn execute_single_call_reads_arguments_and_threads_caller() {
        let client = OpenAiClient::new("http://127.0.0.1:1234/v1");
        client
            .register(
                Tool::builder("echo", None, echo_schema())
                    .options(ToolOptions::default())
                    // Echo both the parsed args *and* the threaded caller context, so
                    // the dispatch path (spawn_managed -> spawn -> ToolContext) is verified.
                    .handler(std::sync::Arc::new(move |ctx, args| {
                        // Echo both the parsed args *and* the threaded caller context, so
                        // the dispatch path (spawn_managed -> spawn -> ToolContext) is verified.
                        Box::pin(async move {
                            Ok(format!("args_object={}|caller_agent|{}", args.is_object(), ctx.caller.goal_id.unwrap_or_default()))
                        })
                    })),
            )
            .unwrap();

        let call = ToolCall { id: "c1".into(), kind: "function".into(), function: FunctionCall { name: "echo".into(), arguments: "{\"path\":\"a\"}".into() } };
        let results = client.execute_tool_calls(&[call], &CallerContext::agent("s1", "g1", 1)).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, "args_object=true|caller_agent|g1");
    }

    #[tokio::test]
    async fn a_stop_during_tool_execution_aborts_the_batch() {
        // Regression: the drive loop only polls the stop signal while streaming the model,
        // so a **Stop** that landed while a tool ran was not honoured until that tool
        // returned on its own — a long command (or one that never returns) left the turn
        // running and the session busy, which reads as "Stop does nothing".
        let client = std::sync::Arc::new(OpenAiClient::new("http://127.0.0.1:1234/v1"));
        client
            .register(
                Tool::builder("slow", None, echo_schema())
                    .options(ToolOptions { parallel: true, ..Default::default() })
                    .handler(std::sync::Arc::new(|_ctx, _args| {
                        Box::pin(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                            Ok("finished".to_string())
                        })
                    })),
            )
            .unwrap();
        let call = ToolCall { id: "c1".into(), kind: "function".into(), function: FunctionCall { name: "slow".into(), arguments: "{}".into() } };

        // A stop that lands after the tool started: the batch reports itself cancelled,
        // and it does so without waiting out the tool.
        let (stop_tx, mut stop_rx) = tokio::sync::mpsc::unbounded_channel();
        let starter = client.clone();
        let first = call.clone();
        let started = std::time::Instant::now();
        let batch = tokio::spawn(async move { starter.execute_tool_calls_until_stopped(&[first], &CallerContext::human(), &mut stop_rx).await });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        stop_tx.send(()).unwrap();
        let (results, stopped) = batch.await.expect("the batch task").expect("no client error");
        assert!(stopped, "a stop during tool execution must be reported to the caller");
        assert!(results.is_empty(), "an aborted call produces no result: {results:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "the stop waited out the tool instead of aborting it");

        // The same batch with nobody stopping it returns its results (the sender stays
        // alive while the turn runs, so the receiver never sees a closed channel).
        let (stop_tx, mut stop_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut quick = call.clone();
        quick.function.name = "echo".into();
        let starter = client.clone();
        client
            .register(
                Tool::builder("echo", None, echo_schema())
                    .options(ToolOptions::default())
                    .handler(std::sync::Arc::new(|_ctx, _args| Box::pin(async move { Ok("done".to_string()) }))),
            )
            .unwrap();
        let batch = tokio::spawn(async move { starter.execute_tool_calls_until_stopped(&[quick], &CallerContext::human(), &mut stop_rx).await });
        let (results, stopped) = batch.await.expect("the batch task").expect("no client error");
        assert!(!stopped, "nobody stopped this batch");
        assert_eq!(results, vec![("c1".to_string(), "done".to_string())]);
        drop(stop_tx);
    }

    #[test]
    fn context_overflow_is_recognised_only_for_400s_with_overload_language() {        // Only a 400 with overflow language is treated as a context overflow;
        // other 4xx/5xx statuses are plain agent-status errors.
        assert!(is_context_overflow_status(400, "The input length exceeds the maximum context length."));
        assert!(is_context_overflow_status(400, "Too many tokens: the context length exceeded."));
        assert!(!is_context_overflow_status(400, "something else failed"));
        assert!(!is_context_overflow_status(500, "The input length exceeds the maximum context length."));
        assert!(!is_context_overflow_status(400, "Bad request"));

        // The local llama.cpp wording, verbatim from its 400 body. Missing this phrase is what made
        // a full context look like a generic provider error instead of a recoverable overflow.
        let llama = r#"{"error":{"code":400,"message":"request (206474 tokens) exceeds the available context size (100096 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":206474,"n_ctx":100096}}"#;
        assert!(is_context_overflow_status(400, llama), "llama.cpp's over-limit 400 must be an overflow");
        assert!(is_context_overflow_status(400, "input (2048 tokens) is larger than the max context size (1024 tokens). skipping"));
        // …and it still has to be a 400: the same body on a 500 is not the overflow signal.
        assert!(!is_context_overflow_status(500, llama));

        let overflow = ClientError::ContextOverflow(400, "max context length".into());
        assert!(overflow.is_context_overflow());
        let other = ClientError::AgentStatus(500, "boom".into());
        assert!(!other.is_context_overflow());
    }

    /// Integration check against a real OpenAI-compatible server: a conversation whose stored
    /// assistant tool call has malformed arguments must still be accepted.
    ///
    /// This is the exact failure mode from the field. llama.cpp's `func_args_not_string`
    /// workaround parses the `arguments` string of every incoming assistant tool call and answers
    /// HTTP 500 when it fails, so the *unrepaired* history below is rejected before a single token
    /// is generated; with the repair the server opens the stream normally.
    ///
    /// Ignored by default because it needs a live server. Run it with:
    ///
    /// ```text
    /// HARNESS_LOCAL_AGENT=http://127.0.0.1:1919/v1 \
    ///   cargo test -p harness-client -- --ignored a_poisoned_history
    /// ```
    #[tokio::test]
    #[ignore = "needs a live OpenAI-compatible server at HARNESS_LOCAL_AGENT"]
    async fn a_poisoned_history_is_repaired_before_a_real_server_sees_it() {
        let Ok(base) = std::env::var("HARNESS_LOCAL_AGENT") else {
            panic!("set HARNESS_LOCAL_AGENT to an OpenAI-compatible base URL, e.g. http://127.0.0.1:1919/v1");
        };
        let client = OpenAiClient::new(base);
        // A backslash immediately before a raw newline inside the string: the shape the server
        // rejected with "forbidden character after backslash".
        let malformed = "{\"command\":\"cd /a && \\\nexport B=1\"}";
        let messages = vec![
            Message::system("You are a coding agent."),
            Message::user("continue"),
            Message::assistant_tool_calls(vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall { name: "bash".into(), arguments: malformed.into() },
            }]),
            Message::tool_result("c1", "boom"),
        ];
        let stream = client
            .stream_with_model(&messages, None, "m")
            .await
            .expect("a real server must accept the repaired history");
        drop(stream);
    }
}
