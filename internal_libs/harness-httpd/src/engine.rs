//! The per-session runtime.
//!
//! [`SessionEngine`] owns the conversation's event-sourced [`EventLog`] (the
//! source of truth) plus the three subsystems that step off it: the token
//! [`Meter`], the [`CompactionEngine`], and the context-injection [`ContextEngine`].
//! One is built per session and lives behind an `Arc<Mutex<…>>` in the
//! [`SessionBridge`](super::SessionBridge); the orchestrator
//! (`harness_core`) steps it, the HTTP router reads it.
//!
//! The log is replayed to a [`Surface`] whenever the API needs the derived
//! transcript ([`EventLog::resolve`]); the whole log persists as `events` (see
//! `harness_database`), so a restart rebuilds the engine from disk. The summarizer,
//! system prompt, and compaction policy are *injected* (built by the app's engine
//! factory in `harness_core`), so this crate holds no concrete choice about the
//! model it summarizes with or the policy it compacts by.

use std::sync::Arc;

use std::collections::HashMap;

use harness_client::api::Message;
use harness_compaction::{
    CompactionEngine, CompactionError, CompactionOutcome, CompactionPlan, CompactionPolicy, Summarization, Summarizer,
};
use harness_context::{Clock, ContextEngine, InstructionsConfig, RealClock};
use harness_goals::{GoalSnapshot, GoalSystem, GoalView};
use harness_metering::{price_context, price_text, Meter, PressureProjection, StreamRate, Throughput, UsageProjection};
use harness_surface::{AttributedGoalMessage, Event, EventLog, GoalChangePayload, ImageAttachment, SeqNo, TodoItem, TurnEndReason};

use super::{MessageRow, SessionEvent, ToolCallInfo};

/// The context window assumed when a config does not pin one. Modern models
/// default to 128k tokens; the engine is agnostic and reads it from the injector.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// The config bits the engine needs to boot a session. Built by the app's engine
/// factory (in `harness_core`) from the resolved [`Config`] and captured there, so
/// every session shares the same system prompt, context window, timezone, and
/// compaction policy.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// The canonical system prompt (seeded into the section registry at boot).
    pub system_prompt: String,
    /// The model context window the pressure projection is measured against.
    pub context_window: u64,
    /// The temporal anchor's timezone offset in seconds (0 == UTC).
    pub tz_offset_secs: i32,
    /// The compaction policy (threshold / retain / summarization budget).
    pub compaction_policy: CompactionPolicy,
    /// The workspace-instruction policy (byte budget, root markers, candidate
    /// names, user-global home). Every session of this deployment discovers its
    /// `AGENTS.md` family with it.
    pub instructions: InstructionsConfig,
}

/// The per-session identity plus the runtime bits that survive a reload.
#[derive(Debug, Clone)]
pub struct EngineSeed {
    /// This conversation's uuid (`session_<id>.yaml` on disk).
    pub id: String,
    /// The uuid of the workspace this conversation belongs to.
    pub workspace: String,
    /// The display name shown in the side panel.
    pub name: String,
    /// The last model used for this conversation (may be `None`).
    pub model: Option<String>,
    /// The provider that model is served by (a `models-settings.yml` provider id).
    ///
    /// `provider` + `model` is the session's **route**: a model id alone does not say where to
    /// send it. A session missing either half has no route and its turn is refused rather than
    /// guessed at.
    pub provider: Option<String>,
    /// Creation date (`YYYY-MM-DD`), kept so a persisted round-trip is stable.
    pub created: String,
    /// The workspace root directory, so the context engine can load + react to its
    /// instruction files. `None` (or a missing directory) simply skips loading, and a
    /// missing directory is logged as a warning — a workspace root that does not exist is a
    /// silent loss of `AGENTS.md` and a confusing failure for every file/shell tool.
    pub workspace_root: Option<String>,
}

impl EngineSeed {
    /// Build a seed from the identity fields of a persisted [`harness_database::Session`].
    pub fn from_session(session: &harness_database::Session) -> Self {
        EngineSeed {
            id: session.id.clone(),
            workspace: session.workspace.clone(),
            name: session.name.clone(),
            model: session.model.clone(),
            provider: session.provider.clone(),
            created: session.created.clone(),
            workspace_root: None,
        }
    }
}

/// A snapshot of context occupancy: how full the window is, plus a per-part token
/// breakdown the frontend renders as a "context full" meter.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OccupancyBreakdown {
    /// Heuristic tokens consumed by the system prompt.
    pub system_prompt: u64,
    /// Heuristic tokens consumed by the tool schemas.
    pub tool_schemas: u64,
    /// Heuristic tokens consumed by the conversation transcript.
    pub conversation: u64,
}

/// Context occupancy for one session.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Occupancy {
    /// The context window this pressure is measured against.
    pub context_window: u64,
    /// The current prompt-side token price.
    pub pressure_tokens: u64,
    /// Projected free space in the window (`window − current`), floored at zero.
    pub projected_tokens: u64,
    /// The token breakdown across the three context parts.
    pub breakdown: OccupancyBreakdown,
}

/// Rows a fresh snapshot ships: the tail window of the conversation.
///
/// A session with hundreds of steps would otherwise send all of them on every connect; the window
/// keeps the first paint bounded, and the rest is a page away.
pub const INITIAL_ROWS: usize = 200;

/// Rows one older page returns.
pub const PAGE_ROWS: usize = 100;

/// Whether a row opens a turn (the operator's message, a goal's continuation, a notice).
///
/// Windows and pages are cut here, so one never begins in the middle of a turn — a tool call and
/// its result stay together, which is what the conversation's folding needs.
fn starts_turn(row: &MessageRow) -> bool {
    matches!(row, MessageRow::User { .. })
}

/// Whether a user row is one of the engine's own **context injections** (the per-step temporal
/// anchor, the runtime-telemetry snapshots) rather than something the operator wrote.
///
/// The conversation view hides these and the message count does not count them. The patterns mirror
/// `frontend/src/rows.js`, because the browser has to reach the same total the backend reports for
/// the rows it has *not* loaded.
fn is_injected_context(text: &str) -> bool {
    let flat = text.trim_start();
    flat.starts_with("Time sampled while preparing turn")
        || flat.starts_with("## Dynamic Runtime Context (snapshot)")
        || flat.starts_with("Current runtime context: none.")
}

/// Whether a user row is the harness's own **background-job notice** rather than a message.
///
/// The harness injects the notice as a user turn when a job settles (`background job bash-1 (bash:
/// make) finished [status: completed, exit 0]. Read its output with job_output.`). The conversation
/// renders it as one short line and the message count leaves it out — the operator never wrote it.
/// Mirrors `jobNotice` in `frontend/src/rows.js`.
fn is_job_notice(text: &str) -> bool {
    let flat = text.trim();
    flat.starts_with("background job ")
        && flat.contains(" finished ")
        && flat.trim_end_matches('.').ends_with("Read its output with job_output")
}

/// Whether a row is a **message**: the operator's turn or the agent's reply.
///
/// A row is not a message — a thinking phase, the tool calls and their results, and the
/// stopped/error notices are parts of a turn. Mirrors `conversationMessageCount`.
fn is_message(row: &MessageRow) -> bool {
    match row {
        MessageRow::User { text, .. } => !is_injected_context(text) && !is_job_notice(text),
        MessageRow::Content { text, .. } => !is_job_notice(text),
        _ => false,
    }
}

/// How many messages the rows hold (see [`is_message`]).
///
/// The snapshot's rows are only a window, so this is the one number the browser cannot derive from
/// them: it counts the whole conversation, and the browser adds whatever it has loaded since.
pub fn message_count(rows: &[super::RowView]) -> usize {
    rows.iter().filter(|view| is_message(&view.row)).count()
}

/// Where a window of at most `max_rows` rows begins: back from the end, then further back to the row
/// that opens a turn. `0` means the window holds everything from the beginning.
fn window_start(rows: &[super::RowView], max_rows: usize) -> usize {
    if rows.len() <= max_rows {
        return 0;
    }
    let mut start = rows.len() - max_rows;
    while start > 0 && !starts_turn(&rows[start].row) {
        start -= 1;
    }
    start
}

/// The runtime for one session: an event-sourced log plus the meter, compaction,
/// and context engines that drive it.
pub struct SessionEngine {
    /// Per-session identity (and the workspace root, for instructions).
    pub seed: EngineSeed,
    /// The source of truth: the append-only event log.
    log: EventLog,
    /// Token accounting + context pressure.
    meter: Meter,
    /// The most recent provider usage observed for an in-flight response, kept so
    /// `commit_usage` can persist it as an [`Event::UsageCommit`] (the log is how
    /// the cumulative usage survives a restart).
    active_usage: Option<harness_client::api::Usage>,
    /// Prompt assembly, dynamic projection, and temporal anchoring.
    context: ContextEngine,
    /// The clock driving temporal anchoring (defaults to the real system clock;
    /// tests may inject a fixed one for deterministic elapsed-time assertions).
    clock: Arc<dyn Clock + Send + Sync>,
    /// Range/tool compaction.
    compaction: CompactionEngine,
    /// Turns a prefix-aligned prompt into a summary (the real model call).
    summarizer: Box<dyn Summarizer + Send>,
    /// The current system prompt (kept in sync with the last request envelope).
    system_prompt: String,
    /// The current tool schemas JSON (kept in sync with the last request envelope).
    tool_schemas: String,
    /// Turn + step counters (for the next [`Event::TurnStart`]/[`Event::StepStart`]).
    turn: u64,
    step: u64,
    /// The visible, flattened rows (mirrors the frontend's `applyEvent`).
    rows: Vec<super::RowView>,
    /// The broadcast channel pushed to this session's websockets.
    events: tokio::sync::broadcast::Sender<SessionEvent>,
    /// The last pressure projection we broadcast, so we only re-notify on change.
    last_pressure: Option<PressureProjection>,
    /// The event-log length at the last compaction broadcast, so each compaction
    /// lifecycle event (Start/Prune/Summary/End) is broadcast exactly once. The
    /// orchestrator runs `run_compaction` every step, so re-broadcasting the same
    /// recorded events would double-render them on the frontend.
    last_compaction_emit_len: usize,
    /// The autonomous goal registry. The driver, engine, and model tools all share
    /// this (it is cheaply cloned — the registry sits behind `Arc`s). A live,
    /// human-originated goal starts Armed; a restored or forked session loads Disarmed.
    goals: GoalSystem,
    /// The last persisted durable snapshot per goal, used to diff goal-state changes
    /// into `GoalChange` events (both lifecycle transitions and round-ticks). The
    /// [`GoalSystem`] holds the in-memory truth; this tracks what is on the log so we
    /// persist each change exactly once (see Invariant #1).
    last_goal: std::sync::Mutex<HashMap<String, GoalChangePayload>>,
    /// The agent's task list for the turn that is running (the `todos` projection).
    /// A `todo_write` call replaces it wholesale; the next `TurnStart` retires it when
    /// the turn that just ended finished cleanly, so a finished checklist stays visible
    /// for review until new work begins — while an interrupted turn's list survives into
    /// its continuation (a stop, or a restart saying "continue").
    todos: Vec<TodoItem>,
    /// The tool calls the model is still **writing**: its argument deltas, accumulated
    /// per call index. A large `write`/`edit`/`bash` payload arrives token by token, and
    /// without this the operator sees nothing at all while it is generated. Each entry
    /// disappears when its result arrives (the command ran, so its composition is spent);
    /// the snapshot carries what is left, so a reload or a session switch mid-composition
    /// shows the tokens that already streamed instead of an empty view.
    composing: Vec<super::ComposingCall>,
    /// The checkpoint a compaction pass is writing (or has just written), accumulated from the
    /// summarizer's stream. Stage 2 is a model call, so for a large context this is tens of
    /// seconds in which nothing else moves; the snapshot carries the fragments so a browser
    /// (or one that reconnects) can watch the harness compress its own context.
    ///
    /// `active` is true only while the call is in flight; the text stays until the turn ends,
    /// because the checkpoint is worth reading even after it has been committed.
    compaction_stream: super::CompactionView,
    /// The provider request the harness is waiting to retry (`SessionEvent::ProviderRetry`), kept so a
    /// browser that connects mid-wait is not blind. Cleared as soon as the provider answers, or when
    /// the turn ends.
    retry: Option<super::RetryView>,
    /// How fast the model is writing (the status bar's `tok/s`). It is fed the characters of
    /// every streamed delta and priced with the same 4-characters-per-token ratio the context
    /// meter uses; at a response's end the provider's own output count makes the measurement
    /// exact. The tracker owns the window and the throttle — see `harness_metering::Throughput`.
    throughput: Throughput,
    /// A measurement waiting to be broadcast, parked by the delta that produced it so the rate
    /// is sent *after* the delta it follows rather than before it.
    pending_rate: Option<StreamRate>,
    /// Whether a turn is currently open (after `TurnStart`, before `TurnEnd`). The
    /// `todo/write` log invariant is that the event only ever lands inside one.
    turn_open: bool,
}

impl EngineConfig {
    /// A reasonable fallback config (short prompt, default window + policy). The
    /// real app builds one from the resolved `Config`; this backs the standalone
    /// server + tests that never drive a real model.
    pub fn default() -> Self {
        EngineConfig {
            system_prompt: "You are the harness agent.".to_string(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            tz_offset_secs: 0,
            compaction_policy: CompactionPolicy::default(),
            // The standalone factory is deterministic: it never reaches into the
            // operator's home directory (the app wires the user-global scope).
            instructions: InstructionsConfig::default().without_user_home(),
        }
    }
}

/// The client and model a session's summarizer writes with: its provider's transport, and its own
/// model. `None` when the session has no route yet (or its provider is gone) — the engine then
/// summarizes with the stub, and refuses to use an empty checkpoint.
fn summarizer_client(
    pool: &crate::provider::ProviderPool,
    seed: &EngineSeed,
) -> Option<(Arc<harness_client::OpenAiClient>, String)> {
    let provider = seed.provider.as_deref()?;
    let model = seed.model.clone()?;
    Some((pool.client_for(provider)?, model))
}

/// The injected factory that boots a session's [`SessionEngine`] from its seed. The
/// app provides it (it knows how to build the summarizer + config); the hub calls it
/// once per live session, so this crate never hard-codes the model it summarizes with.
///
/// It is an `Arc<dyn Fn + Send + Sync>` so the hub (axum router state) can clone the
/// handle cheaply and share it across tasks — the factory needs no mutable capture,
/// only the owned summarizer + config it closes over.
pub type EngineFactory = Arc<dyn Fn(EngineSeed, tokio::sync::broadcast::Sender<SessionEvent>) -> SessionEngine + Send + Sync>;

impl SessionEngine {
    /// A factory that boots engines with the stub summarizer (the standalone server
    /// + tests that don't drive a real model).
    pub fn default_factory() -> EngineFactory {
        Arc::new(|seed, events| {
            SessionEngine::new(seed, Box::new(StubSummarizer), EngineConfig::default(), String::new(), events)
        })
    }

    /// The production factory: engines boot with the real system prompt and the
    /// registered tool schemas, so the token meter prices the **actual** request
    /// envelope — the status bar's occupancy and the compaction trigger are then
    /// measured against what is really sent, not a placeholder.
    ///
    /// `tool_schemas` is called at engine construction — sessions are registered after the tools
    /// are — with the session's seed, so it sees both the current registry and *which* session is
    /// being built. That is what lets a workspace's settings decide the list a model is offered.
    pub fn engine_factory(
        context_window: Option<u64>,
        instructions: InstructionsConfig,
        system_prompt: String,
        tool_schemas: Arc<dyn Fn(&EngineSeed) -> String + Send + Sync>,
        summarizer: SummarizerChoice,
    ) -> EngineFactory {
        Arc::new(move |seed, events| {
            let mut config = EngineConfig::default();
            config.system_prompt = system_prompt.clone();
            if let Some(window) = context_window.filter(|window| *window > 0) {
                config.context_window = window;
            }
            config.instructions = instructions.clone();
            // Each session summarizes through its own provider, with its own model.
            let summarizer: Box<dyn Summarizer + Send> = match &summarizer {
                SummarizerChoice::Pool { pool } => match summarizer_client(pool, &seed) {
                    Some((client, model)) => Box::new(ClientSummarizer::new(client, model)),
                    None => Box::new(StubSummarizer),
                },
                SummarizerChoice::Stub => Box::new(StubSummarizer),
            };
            let schemas = tool_schemas(&seed);
            SessionEngine::new(seed, summarizer, config, schemas, events)
        })
    }

    /// A factory that boots engines with the stub summarizer, an operator-forced
    /// context window, and the deployment's instruction policy.
    pub fn default_factory_with_context_window_and_instructions(
        context_window: Option<u64>,
        instructions: InstructionsConfig,
    ) -> EngineFactory {
        Arc::new(move |seed, events| {
            let mut config = EngineConfig::default();
            if let Some(window) = context_window.filter(|window| *window > 0) {
                config.context_window = window;
            }
            config.instructions = instructions.clone();
            SessionEngine::new(seed, Box::new(StubSummarizer), config, String::new(), events)
        })
    }

    /// A factory that boots engines with the stub summarizer and an operator-forced
    /// context window (`None` keeps the built-in default).
    ///
    /// The window feeds the meter, so forcing a small value makes context pressure
    /// reach the compaction threshold almost immediately. That is a test hook — the
    /// app wires `--force-ctx-size` here — not a production knob.
    pub fn default_factory_with_context_window(context_window: Option<u64>) -> EngineFactory {
        Arc::new(move |seed, events| {
            let mut config = EngineConfig::default();
            if let Some(window) = context_window.filter(|window| *window > 0) {
                config.context_window = window;
            }
            SessionEngine::new(seed, Box::new(StubSummarizer), config, String::new(), events)
        })
    }

    /// A factory that boots engines with the stub summarizer and the given clock
    /// (used by tests that need a deterministic clock for temporal anchoring).
    pub fn default_factory_with(clock: Arc<dyn Clock + Send + Sync>) -> EngineFactory {
        Arc::new(move |seed, events| {
            SessionEngine::new_with_clock(seed, Box::new(StubSummarizer), EngineConfig::default(), String::new(), events, clock.clone())
        })
    }

    /// Boot a fresh, empty runtime over the injected summarizer, config, and tool
    /// schemas. No log is replayed yet — call [`SessionEngine::restore`] with the
    /// persisted `events` to rebuild a session from disk.
    pub fn new(
        seed: EngineSeed,
        summarizer: Box<dyn Summarizer + Send>,
        config: EngineConfig,
        tool_schemas: String,
        events: tokio::sync::broadcast::Sender<SessionEvent>,
    ) -> Self {
        Self::new_with_clock(seed, summarizer, config, tool_schemas, events, Arc::new(RealClock))
    }

    /// Boot a fresh runtime over the injected summarizer, config, and tool schemas,
    /// using the given clock for temporal anchoring. No log is replayed yet.
    pub fn new_with_clock(
        seed: EngineSeed,
        summarizer: Box<dyn Summarizer + Send>,
        config: EngineConfig,
        tool_schemas: String,
        events: tokio::sync::broadcast::Sender<SessionEvent>,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Self {
        Self::with_log(
            seed,
            summarizer,
            config,
            tool_schemas,
            events,
            clock,
            EventLog::new(),
            0,
            0,
        )
    }

    /// Boot a runtime over an existing log (its turn/step counters derived from the
    /// log), used by [`SessionEngine::restore`].
    fn with_log(
        seed: EngineSeed,
        summarizer: Box<dyn Summarizer + Send>,
        config: EngineConfig,
        tool_schemas: String,
        events: tokio::sync::broadcast::Sender<SessionEvent>,
        clock: Arc<dyn Clock + Send + Sync>,
        mut log: EventLog,
        turn: u64,
        step: u64,
    ) -> Self {
        let mut context = ContextEngine::new(config.tz_offset_secs);
        // Load + react to the workspace's instruction files, if a root is available.
        if let Some(root) = &seed.workspace_root {
            let root = std::path::Path::new(root);
            if root.is_dir() {
                context.load_workspace_instructions(
                    root,
                    config.instructions.clone(),
                    Box::new(harness_context::FileSystem),
                );
            } else {
                // A session whose workspace root does not exist is a *silent* loss of the
                // workspace instructions (`AGENTS.md` and friends) and a confusing failure for
                // every file/shell tool (`failed to spawn bash: No such file or directory`,
                // because the spawn's working directory is gone). Say so: the path a caller
                // passed may have been resolved against a different working directory.
                harness_log::warn(
                    "harness-httpd",
                    format!(
                        "session {}: workspace root '{}' is not a directory; no workspace instructions will be injected",
                        seed.id,
                        root.display()
                    ),
                );
            }
        }
        // Seed the system-prompt assembly with the base prompt (rendered first).
        context.add_section(-1000, "core", config.system_prompt.clone());

        // Persist the canonical envelope + context window for audit/metering.
        log.append_request_header(&config.system_prompt, &tool_schemas);
        log.append_request_context(config.context_window);

        let mut meter = Meter::new(config.context_window);
        meter.update_context(&config.system_prompt, &tool_schemas, &[]);

        Self {
            seed,
            log,
            meter,
            active_usage: None,
            context,
            clock,
            compaction: CompactionEngine::new(config.compaction_policy),
            summarizer,
            system_prompt: config.system_prompt,
            tool_schemas,
            turn,
            step,
            rows: Vec::new(),
            events,
            last_pressure: None,
            last_compaction_emit_len: 0,
            goals: GoalSystem::new(),
            last_goal: std::sync::Mutex::new(HashMap::new()),
            todos: Vec::new(),
            composing: Vec::new(),
            compaction_stream: super::CompactionView::default(),
            retry: None,
            throughput: Throughput::new(),
            pending_rate: None,
            turn_open: false,
        }
    }

    /// Replay a persisted event log, rebuilding the surface and resetting the
    /// turn/step counters to the highest value seen so new boundaries re-sequences
    /// cleanly.
    pub fn restore(&mut self, events: &[Event]) {
        if !events.is_empty() {
            self.log = EventLog::from_events(events);
            // Reset the counters so the next TurnStart/StepStart does not collide,
            // and re-fold every persisted response's usage so the cumulative Token
            // Usage Projection is identical to the pre-restart snapshot
            // (Invariant #1: persist → reload → token metrics match).
            let (mut max_turn, mut max_step) = (0u64, 0u64);
            let mut last_usage: Option<harness_client::api::Usage> = None;
            for e in self.log.events() {
                match e {
                    Event::TurnStart { turn, .. } => max_turn = max_turn.max(*turn),
                    Event::StepStart { turn, step, .. } => {
                        if *turn == max_turn {
                            max_step = max_step.max(*step);
                        }
                    }
                    Event::UsageCommit { usage, .. } => {
                        self.meter.restore_committed_usage(usage);
                        last_usage = Some(usage.clone());
                    }
                    _ => {}
                }
            }
            self.turn = max_turn + 1;
            self.step = max_step + 1;
            // Re-price the whole context from the reconstructed transcript, measured against the
            // envelope the session **actually sent last**. The latest `RequestHeader` carries the
            // composed system prompt (tool guidance, skills catalog, workspace line, date) and the
            // tool schemas as they went on the wire; the engine's construction-time copies are only
            // the base prompt and whatever the registry held at boot. Without this a resumed
            // session under-reports its own prompt — the meter must price what the next request
            // will really carry, or compaction triggers late.
            if let Some((system_prompt, tool_schemas)) = self.log.last_envelope() {
                self.system_prompt = system_prompt.to_string();
                self.tool_schemas = tool_schemas.to_string();
            }
            let messages = self.resolve();
            self.meter
                .update_context(&self.system_prompt, &self.tool_schemas, &messages);
            // A resumed session must not fall back to the raw 4-characters-per-token guess for its
            // first turn: the last committed response carries the provider's exact prompt-token
            // count for this very context, so re-apply that calibration before the trigger is ever
            // consulted.
            if let Some(usage) = &last_usage {
                self.meter.restore_anchor(usage);
            }
            self.emit_pressure();
            // Rebuild the visible rows from the reconstructed transcript (they were
            // left empty by `with_log`) so a reloaded session renders its history.
            self.rows_from_messages();
            // Rebuild the goal registry from the persisted goal events. Goals load
            // Disarmed (Invariant #5) so a restart or fork can never auto-drive a
            // runaway loop — one that was Active comes back **Paused** — and seed the
            // diff tracker with what we just replayed, so the next write persists the
            // demotion and the log stops calling a goal Active that nothing may drive.
            let goals = self.log.goals();
            self.goals.restore(&goals);
            *self.last_goal.lock().expect("goal diff mutex poisoned") = goals.into_iter().map(|g| (g.goal_id.clone(), g)).collect();
            // The task list is a projection over the same log: adopting the latest
            // `todo/write` reproduces exactly what a live session shows. The fold retires
            // a list only after a cleanly finished turn, so a session the process left
            // mid-turn comes back still showing the plan its continuation will resume. A
            // restored session is *not* mid-turn, so no turn is open until the
            // orchestrator starts one.
            self.todos = self.log.todos();
            self.turn_open = false;
        }
    }

    // --- Appends (orchestrator writes the log through these) -------------------

    /// Append a user message to the log, fold its row, and broadcast it.
    pub fn append_user(&mut self, text: String) -> SeqNo {
        self.append_user_with_images(text, Vec::new())
    }

    /// Append a user message carrying attached images (vision input), fold its row, and
    /// broadcast it — the images go out as references so both the browser and the request
    /// builder can use them (see [`harness_surface::ImageAttachment`]).
    pub fn append_user_with_images(&mut self, text: String, images: Vec<harness_surface::ImageAttachment>) -> SeqNo {
        let seq = self.log.append_user_with_images(text.clone(), images.clone());
        self.record(&SessionEvent::UserMessage { text, images });
        seq
    }

    /// Append an assistant node (content, tool calls, or both). When the turn ends
    /// with plain content it folds a `Content` row, emits `Content`, and marks the
    /// turn complete; when it requests tool calls it folds a `ToolCalls` row and
    /// leaves the loop running (no `TurnComplete`). A `None`/`None` finish reuses the
    /// already-streamed content row (so a streamed reply is never doubled).
    pub fn append_assistant(
        &mut self,
        content: Option<String>,
        tool_calls: Option<Vec<harness_client::api::ToolCall>>,
    ) -> SeqNo {
        let seq = self.log.append_assistant(content.clone(), tool_calls.clone());
        match &tool_calls {
            Some(calls) => {
                let info = tool_call_info(calls);
                self.record(&SessionEvent::ToolCalls { calls: info });
            }
            None => {
                if let Some(c) = &content {
                    if !c.is_empty() {
                        self.record(&SessionEvent::Content { text: c.clone() });
                    }
                }
                self.record(&SessionEvent::TurnComplete);
            }
        }
        seq
    }

    // --- Pending agent input (the inbox) ---------------------------------------

    /// The agent's pending-message lists, folded from the log.
    pub fn inbox(&self) -> harness_surface::InboxState {
        self.log.inbox()
    }

    /// Append one message to a pending list and broadcast the new inbox view.
    ///
    /// Nothing enters the transcript here: a pending message is claimed at a step/turn boundary and
    /// appended as an ordinary user node then, which is what lets the operator edit or remove it —
    /// and what keeps a steer from touching the request already in flight.
    pub fn inbox_append(&mut self, target: harness_surface::InboxTarget, message: harness_surface::PendingMessage) {
        let splice = self.log.inbox().splice(target, isize::MAX, 0, vec![message], false);
        self.record_inbox(splice);
    }

    /// Prepend one message to a pending list (it will be claimed first).
    pub fn inbox_prepend(&mut self, target: harness_surface::InboxTarget, message: harness_surface::PendingMessage) {
        let splice = self.log.inbox().splice(target, 0, 0, vec![message], false);
        self.record_inbox(splice);
    }

    /// Replace one pending message in place (the edit endpoint). Returns whether it was pending.
    pub fn inbox_replace(&mut self, id: &str, message: harness_surface::PendingMessage) -> bool {
        let state = self.log.inbox();
        let Some((target, index)) = state.locate(id) else { return false };
        let splice = state.splice(target, index as isize, 1, vec![message], false);
        self.record_inbox(splice);
        true
    }

    /// Remove one pending message (the delete endpoint). Returns whether it was pending.
    ///
    /// The removal is marked canceled, so a replay can tell a discarded message from a delivered
    /// one.
    pub fn inbox_remove(&mut self, id: &str) -> bool {
        let state = self.log.inbox();
        let Some((target, index)) = state.locate(id) else { return false };
        let splice = state.splice(target, index as isize, 1, Vec::new(), true);
        self.record_inbox(splice);
        true
    }

    /// Discard every pending message, steering before queued.
    pub fn inbox_clear(&mut self) {
        let state = self.log.inbox();
        let mut splices = Vec::new();
        if !state.next_step.is_empty() {
            splices.push(state.splice(harness_surface::InboxTarget::NextStep, 0, state.next_step.len(), Vec::new(), true));
        }
        if !state.next_turn.is_empty() {
            splices.push(state.splice(harness_surface::InboxTarget::NextTurn, 0, state.next_turn.len(), Vec::new(), true));
        }
        if splices.is_empty() {
            return;
        }
        for splice in splices {
            self.log.append_inbox_splice(splice);
        }
        self.emit_inbox();
    }

    /// Move one **queued** prompt into the running turn's steering list. Returns whether it was a
    /// queued prompt to move.
    ///
    /// This is what the UI's "steer" action does with an item the server already holds: it is not a
    /// new message, it is the same message admitted at the next step instead of in its own turn.
    pub fn inbox_steer(&mut self, id: &str) -> bool {
        let state = self.log.inbox();
        let Some((harness_surface::InboxTarget::NextTurn, index)) = state.locate(id) else { return false };
        let message = state.next_turn[index].clone();
        // Take it out of the queue (canceled: it is being moved, not delivered from there)…
        let removed = state.splice(harness_surface::InboxTarget::NextTurn, index as isize, 1, Vec::new(), true);
        self.log.append_inbox_splice(removed);
        // …and put the same identity on the steering list.
        let moved = self.log.inbox().splice(harness_surface::InboxTarget::NextStep, isize::MAX, 0, vec![message], false);
        self.record_inbox(moved);
        true
    }

    /// **Demote** every steering message to the queued list, at the front, keeping its identity and
    /// its order.
    ///
    /// A stop ends the turn those messages were steering into: from then on there is no step
    /// boundary to read them at, and leaving them on the steering list is a lie the UI tells
    /// ("steering the turn that is running" with nothing running). On the queue they are ordinary
    /// pending prompts again — claimed one at a time, in order, ahead of what was queued after them
    /// and ahead of any goal round.
    pub fn demote_steering(&mut self) {
        let state = self.log.inbox();
        if state.next_step.is_empty() {
            return;
        }
        let moved = state.next_step.clone();
        // Take them off the steering list (canceled: they are being moved, not delivered there)…
        let removed = state.splice(harness_surface::InboxTarget::NextStep, 0, moved.len(), Vec::new(), true);
        self.log.append_inbox_splice(removed);
        // …and put them at the *front* of the queue, in the order they were written: they were
        // meant to be read first, and they were written before whatever is already queued.
        let queued = self.log.inbox().splice(harness_surface::InboxTarget::NextTurn, 0, 0, moved, false);
        self.record_inbox(queued);
    }

    /// Claim the batch for one boundary: every steering message, plus — only for a turn boundary —
    /// exactly one queued prompt.
    ///
    /// The claimed messages are removed from the durable inbox and returned in delivery order, for
    /// the drive loop to append to the transcript as ordinary user nodes. A **held** inbox (a stop)
    /// claims nothing, so a wake that arrived with the pending messages cannot restart work the
    /// operator stopped.
    pub fn inbox_claim(&mut self, target: harness_surface::InboxTarget) -> Vec<harness_surface::PendingMessage> {
        let state = self.log.inbox();
        if state.held {
            return Vec::new();
        }
        let mut claimed: Vec<harness_surface::PendingMessage> = state.next_step.clone();
        if target == harness_surface::InboxTarget::NextTurn {
            if let Some(first) = state.next_turn.first() {
                claimed.push(first.clone());
            }
        }
        if claimed.is_empty() {
            return claimed;
        }
        for splice in state.claim_splices(target) {
            self.log.append_inbox_splice(splice);
        }
        self.emit_inbox();
        claimed
    }

    /// **Hold** the inbox: a stop. Pending messages stay pending — they are the operator's, and
    /// dropping them would lose work — but nothing is claimed until [`SessionEngine::release_inbox`].
    ///
    /// This is what makes "stop means stopped" cover the queue: without it, the wake a handed-over
    /// message already sent would drain it the moment the stopped turn unwound.
    pub fn hold_inbox(&mut self) {
        if self.log.append_inbox_hold(true).is_some() {
            self.emit_inbox();
        }
    }

    /// Release the hold: the operator asked for work again. Returns whether it was held.
    pub fn release_inbox(&mut self) -> bool {
        let released = self.log.append_inbox_hold(false).is_some();
        if released {
            self.emit_inbox();
        }
        released
    }

    /// Whether a stop is currently holding the pending inbox.
    pub fn inbox_held(&self) -> bool {
        self.log.inbox().held
    }

    /// Record one inbox splice and broadcast the resulting view.
    fn record_inbox(&mut self, splice: harness_surface::InboxSplice) {
        self.log.append_inbox_splice(splice);
        self.emit_inbox();
    }

    /// Broadcast the current pending inbox.
    fn emit_inbox(&mut self) {
        let inbox = self.log.inbox();
        let _ = self.events.send(SessionEvent::Inbox {
            messages: super::queued_messages(&inbox),
            held: inbox.held,
        });
    }

    /// Append a tool execution result to the log, fold its row, and broadcast it.
    pub fn append_tool_result(&mut self, call_id: String, content: String) -> SeqNo {
        self.append_tool_result_with_meta(call_id, content, None)
    }

    /// Append a tool result carrying the tool's **presentation metadata** — the applied diff of an
    /// edit, say. The metadata is logged (so a restored session draws the same card), folded onto
    /// the row, and broadcast; the model-facing `content` is untouched by it.
    ///
    /// A tool result is also the moment a **goal** tool's mutation becomes true: `create_goal`,
    /// `update_goal` (pause/resume/complete) and `get_goal` all run against the goal system in
    /// memory, and the diff that turns a change into a `GoalChange` event used to run only at the
    /// end of the turn (or of an autonomous round). A turn that creates a goal and then keeps
    /// working — the ordinary case — therefore left the goal panel stale for as long as the turn
    /// ran, and a completion that ended the drive could go unannounced for just as long. Flushing
    /// here puts the change on the live stream in the same step as the tool card that caused it.
    pub fn append_tool_result_with_meta(&mut self, call_id: String, content: String, meta: Option<serde_json::Value>) -> SeqNo {
        let seq = self.log.append_tool_result_with_meta(call_id.clone(), content.clone(), meta.clone());
        self.record(&SessionEvent::ToolResult { call_id, content, meta });
        self.persist_goals();
        seq
    }

    /// Append an OpenAI-style transcript message to the log **without** folding a
    /// visible row or broadcasting it. The orchestrator uses this to persist the
    /// durable conversation (the transcript the next request resolves from); the
    /// matching visible row is folded separately via [`SessionEngine::record`].
    ///
    /// `system` messages are ignored — they are prepended by the orchestrator for
    /// each request but are never stored in the conversation.
    pub fn append_message(&mut self, message: harness_client::api::Message) {
        match message.role.as_str() {
            "user" => {
                let _ = self.log.append_user(message.content.unwrap_or_default());
            }
            "assistant" => {
                let _ = self.log.append_assistant(message.content, message.tool_calls);
            }
            "tool" => {
                let _ = self.log.append_tool_result(
                    message.tool_call_id.unwrap_or_default(),
                    message.content.unwrap_or_default(),
                );
            }
            _ => {}
        }
    }

    /// Begin a turn. Increments the turn counter and broadcasts `TurnStart`.
    pub fn append_turn_start(&mut self) -> SeqNo {
        let seq = self.log.append_turn_start(self.turn);
        self.turn += 1;
        self.turn_open = true;
        // A new turn retires the previous checklist **only when that turn finished
        // cleanly**: a finished plan must not leak into the next one. An interrupted turn
        // — stopped, blocked, out of tokens, or the process died mid-turn (the
        // restart-and-say-"continue" case) — leaves its list standing, because the work it
        // describes is unfinished. The projection is re-derived from the log, the same
        // fold a replay applies, so a live session and a restored one can never disagree;
        // the UI hears about it only when the list really changed.
        let projected = self.log.todos();
        if projected != self.todos {
            self.todos = projected.clone();
            let _ = self.events.send(SessionEvent::Todos { todos: projected });
        }
        self.record(&SessionEvent::TurnStart);
        seq
    }

    /// Begin a step. Increments the step counter and broadcasts `StepStart`.
    pub fn append_step_start(&mut self) -> SeqNo {
        let seq = self.log.append_step_start(self.turn, self.step);
        self.step += 1;
        self.record(&SessionEvent::StepStart);
        seq
    }

    /// End the current turn with `reason` and broadcast `TurnEnd`.
    pub fn append_turn_end(&mut self, reason: TurnEndReason) -> SeqNo {
        let seq = self.log.append_turn_end(self.turn - 1, reason);
        self.turn_open = false;
        self.record(&SessionEvent::TurnEnd { reason: reason_label(&reason) });
        seq
    }

    // --- Goals (the autonomous-goal subsystem) ---------------------------------

    /// Persist any goal-state change since the last call as a `GoalChange` event on
    /// the log, broadcasting it so the UI can render goal metadata.
    ///
    /// The [`GoalSystem`] holds the in-memory truth (mutated by the round driver and
    /// the model tools); this diffs each goal's durable snapshot against the last one
    /// we persisted and writes one `GoalChange` per changed goal. It detects both
    /// lifecycle transitions (a revision bump) and round-ticks (`rounds_started`
    /// bump) — diffing the durable [`GoalChangePayload`], so in-memory arming never
    /// emits a persisted event. Idempotent between changes.
    pub fn persist_goals(&mut self) {
        let current = self.goals.get_goals();
        let mut last = self.last_goal.lock().expect("goal diff mutex poisoned");
        for view in current {
            let change = GoalChangePayload {
                goal_id: view.goal_id.clone(),
                revision: view.revision,
                objective: view.objective.clone(),
                phase: view.phase,
                origin: view.origin,
                blocker: view.blocker.clone(),
                max_goal_rounds: view.max_goal_rounds,
                rounds_started: view.rounds_started,
                updated: view.updated,
            };
            if last.get(&view.goal_id) == Some(&change) {
                continue;
            }
            self.log.append_goal_change(change.clone());
            // Release the diff lock before broadcasting (record needs &mut self and the
            // channel send must not hold the mutex).
            drop(last);
            self.record(&SessionEvent::GoalChange { change: change.clone() });
            last = self.last_goal.lock().expect("goal diff mutex poisoned");
            last.insert(view.goal_id.clone(), change);
        }
    }

    /// Pause every **Active** goal of this session, recording each transition (with the
    /// reason in the log line) and returning how many were paused.
    ///
    /// This is what the browser's **Stop** means for autonomous work: the user told the
    /// session to stop, so a goal it was driving ends **Paused** — not Active-but-disarmed,
    /// which the next user turn could pick back up. Pausing also disarms (the state machine's
    /// rule), so the drive stops and only an explicit resume starts it again.
    ///
    /// Paused, Blocked and Complete goals are left exactly as they are: the stop is about the
    /// work that was running, not a bulk reset. The caller persists the session afterwards
    /// when anything changed (the log is in memory until it does).
    pub fn pause_active_goals(&mut self, reason: &str) -> usize {
        let active: Vec<(String, u32)> = self
            .goals
            .get_goals()
            .into_iter()
            .filter(|goal| goal.phase == harness_surface::GoalPhase::Active)
            .map(|goal| (goal.goal_id, goal.revision))
            .collect();
        let mut paused = 0usize;
        for (goal_id, revision) in active {
            match self.goals.pause(&goal_id, revision) {
                Ok(_) => {
                    paused += 1;
                    harness_log::info("harness-httpd", format!("goal {goal_id} paused: {reason}"));
                }
                // A goal that changed under us (a CAS conflict, a completion) is skipped
                // rather than aborting the rest.
                Err(err) => harness_log::warn(
                    "harness-httpd",
                    format!("goal {goal_id} could not be paused ({reason}): {err}"),
                ),
            }
        }
        if paused > 0 {
            self.persist_goals();
        }
        paused
    }

    /// Append a goal continuation prompt (`AttributedGoalMessage`). It is a
    /// conversation node: it resolves to a `user` message carrying the goal
    /// attribution (`goal:{id}@{revision}`), folds a visible row (via `record`), and
    /// broadcasts.
    pub fn append_attributed_goal_message(&mut self, msg: AttributedGoalMessage) -> SeqNo {
        let seq = self.log.append_attributed_goal_message(msg.clone());
        self.record(&SessionEvent::AttributedGoalMessage { msg });
        seq
    }

    /// Create an autonomous goal added **by the user** (the REST API / front end).
    ///
    /// It starts **Paused**: the user reviews it and resumes it before the agent begins
    /// working, so a goal typed into the UI never starts an autonomous loop by itself.
    /// An agent-created goal (the `create_goal` tool) starts Active instead.
    ///
    /// Adding a goal **only queues it**. It used to remove every still-live goal the
    /// agent had created, on the reasoning that the user's goals have max priority — but
    /// adding a goal that starts Paused asks for nothing yet, while the agent may be
    /// mid-round on a goal of its own, so the side effect was a destructive surprise:
    /// reported as *"the new one gets paused (correctly), the existing one that was
    /// active gets removed"*, and impossible to reproduce from the panel because a user
    /// goal and an agent goal look identical there. Priority is asserted by **resuming**
    /// a user goal (see the transition route), which is the moment the user asks for
    /// their goal to run. Persists + broadcasts the new goal's `GoalChange`.
    pub fn create_goal(&mut self, objective: impl Into<String>, max_goal_rounds: u64) -> GoalSnapshot {
        let (snapshot, _event) = self
            .goals
            .create_paused(objective, max_goal_rounds)
            .expect("a user-originated goal always creates");
        self.persist_goals();
        snapshot
    }

    /// Record a live/ephemeral event: fold its visible row (if any) and broadcast it.
    ///
    /// Used for streaming deltas (`Thinking`/`Content`/`ToolCall`) and lifecycle
    /// events (`TurnComplete`) that carry no log node.
    pub fn record(&mut self, event: &SessionEvent) {
        // The rows this event folds start here; they are stamped with the sequence they belong to on
        // the way out (see the tail of this function).
        let added_at = self.rows.len();
        // A retry line is about a request that has **not** been answered: the moment the provider
        // speaks (any chunk of a response) or the turn ends, the wait it describes is over. One place,
        // so the live view and the snapshot cannot disagree.
        if matches!(
            event,
            SessionEvent::Content { .. }
                | SessionEvent::Thinking { .. }
                | SessionEvent::ToolCall { .. }
                | SessionEvent::ToolCalls { .. }
                | SessionEvent::Error { .. }
                | SessionEvent::Stopped
                | SessionEvent::TurnComplete
                | SessionEvent::TurnEnd { .. }
        ) {
            self.retry = None;
        }
        match event {
            SessionEvent::UserMessage { text, images } => {
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::User { id: super::next_row_id(), text: text.clone(), images: images.clone() }));
            }
            SessionEvent::Instructions { text } => {
                // Its own row: the user must be able to see when the workspace
                // instructions entered the context (and read what they said).
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::Instructions { id: super::next_row_id(), text: text.clone() }));
            }
            SessionEvent::SystemPrompt { text } => {
                // Same idea, for the prompt itself: the conversation mentions it, the
                // details view audits it (it is never part of the transcript).
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::SystemPrompt { id: super::next_row_id(), text: text.clone() }));
            }
            SessionEvent::Thinking { text } => {
                if !text.is_empty() {
                    match self.rows.last_mut().map(|view| &mut view.row) {
                        Some(MessageRow::Thinking { text: existing, .. }) => existing.push_str(text),
                        _ => {
                            let seq = self.current_seq();
                            self.rows.push(super::RowView::at(
                                seq,
                                MessageRow::Thinking { id: super::next_row_id(), text: text.clone() },
                            ));
                        }
                    }
                    // Reasoning is model output: it counts towards the streaming rate.
                    self.note_streamed(text);
                }
            }
            SessionEvent::Content { text } => {
                if !text.is_empty() {
                    match self.rows.last_mut().map(|view| &mut view.row) {
                        Some(MessageRow::Content { text: existing, .. }) => existing.push_str(text),
                        _ => {
                            let seq = self.current_seq();
                            self.rows.push(super::RowView::at(
                                seq,
                                MessageRow::Content { id: super::next_row_id(), text: text.clone() },
                            ));
                        }
                    }
                    self.note_streamed(text);
                }
            }
            SessionEvent::ToolCall { index, call_id, name, arguments } => {
                // The model is still writing this call. Its argument deltas are what the
                // operator watches while a large file or command is generated, so accumulate
                // them per index (a delta carries the id/name only sometimes, and the
                // arguments only sometimes), keeping the partial JSON as it arrives.
                match self.composing.iter_mut().find(|call| call.index == *index) {
                    Some(entry) => {
                        if !call_id.is_empty() {
                            entry.call_id = call_id.clone();
                        }
                        if name.is_some() {
                            entry.name = name.clone();
                        }
                        entry.arguments.push_str(arguments);
                    }
                    None => self.composing.push(super::ComposingCall {
                        index: *index,
                        call_id: call_id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    }),
                }
                // A tool call's arguments are model output too — the very tokens the operator
                // waits on while a large payload is written.
                self.note_streamed(arguments);
            }
            SessionEvent::ToolCalls { calls } => {
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::ToolCalls { id: super::next_row_id(), tool_calls: calls.clone() }));
                // The assembled calls are authoritative: bind the ids the argument deltas may
                // not have carried, so the per-call clear below can match them by id.
                for call in calls {
                    if let Some(entry) = self.composing.iter_mut().find(|entry| entry.index == call.index) {
                        if !call.call_id.is_empty() {
                            entry.call_id = call.call_id.clone();
                        }
                        entry.name = Some(call.name.clone());
                    }
                }
                // The round's stream is over (the tools are about to run): stop measuring, but
                // keep the measurement the status bar shows.
                self.throughput.round_finished();
            }
            SessionEvent::ToolResult { call_id, content, meta } => {
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::ToolResult {
                    id: super::next_row_id(),
                    call_id: call_id.clone(),
                    content: content.clone(),
                    meta: meta.clone(),
                }));
                // The tool ran: its composition is spent, so the operator's live view of it
                // clears call by call (parallel calls clear independently).
                self.composing.retain(|call| call.call_id != *call_id);
            }
            // A goal continuation prompt is a conversation node: fold a visible row,
            // carrying the goal attribution (the resolved message names it).
            SessionEvent::AttributedGoalMessage { msg } => {
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::User { id: super::next_row_id(), text: msg.text.clone(), images: Vec::new() }));
            }
            SessionEvent::Error { message } => {
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::Error { id: super::next_row_id(), text: message.clone() }));
                // The turn died mid-flight: nothing is being composed any more.
                self.composing.clear();
                // The checkpoint a compaction pass wrote is part of this turn's live view: it
                // stays readable while the turn runs and goes with everything else when the turn
                // ends (the committed checkpoint is a context node from here on).
                self.compaction_stream = super::CompactionView::default();
                self.throughput.round_finished();
            }
            SessionEvent::Stopped => {
                let seq = self.current_seq();
                self.rows.push(super::RowView::at(seq, MessageRow::Stopped { id: super::next_row_id(), text: String::new() }));
                // A stop lands mid-composition or mid-execution; either way the live view is
                // spent (a tool killed by the stop never reaches its `ToolResult`).
                self.composing.clear();
                // The checkpoint a compaction pass wrote is part of this turn's live view: it
                // stays readable while the turn runs and goes with everything else when the turn
                // ends (the committed checkpoint is a context node from here on).
                self.compaction_stream = super::CompactionView::default();
                self.throughput.round_finished();
            }
            // The turn is over (a content-only round completed, or the turn ended): the live
            // view resets rather than lingering into the next turn.
            SessionEvent::TurnComplete | SessionEvent::TurnEnd { .. } => {
                self.composing.clear();
                // The checkpoint a compaction pass wrote is part of this turn's live view: it
                // stays readable while the turn runs and goes with everything else when the turn
                // ends (the committed checkpoint is a context node from here on).
                self.compaction_stream = super::CompactionView::default();
                self.throughput.round_finished();
            }
            // No visible row: turn/step boundaries, pressure,
            // usage (the status bar's numerator/denominator), the streaming rate,
            // compaction lifecycle, a goal snapshot write or a task-list write
            // (metadata, surfaced separately in the UI).
            SessionEvent::StreamRate { .. }
            | SessionEvent::TurnStart
            | SessionEvent::StepStart
            | SessionEvent::ContextPressure { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::CompactionStart
            | SessionEvent::CompactionProgress { .. }
            | SessionEvent::CompactionThinking { .. }
            | SessionEvent::CompactionSummary { .. }
            | SessionEvent::CompactionPrune { .. }
            | SessionEvent::CompactionEnd { .. }
            | SessionEvent::GoalChange { .. }
            | SessionEvent::Todos { .. }
            | SessionEvent::UserQuestion { .. }
            | SessionEvent::UserQuestionResolved { .. }
            | SessionEvent::UserQuestionsEnabled { .. }
            | SessionEvent::JobChange { .. }
            | SessionEvent::Inbox { .. } => {}
            // Metadata with **state**: the composing view draws the wait, and the snapshot carries it
            // so a browser that connects mid-wait sees it too.
            SessionEvent::ProviderRetry { attempt, delay_ms, error, discard_partial } => {
                if *discard_partial {
                    // The request being retried had already streamed part of an answer before its
                    // body stopped (`error decoding response body`). That attempt never finished, so
                    // its live rows are not this turn's reply: drop them — the retried answer is the
                    // only one on screen. The durable transcript never held them (an assistant node
                    // lands at the round's finish), so a reload was always clean; this is what makes
                    // the live view match. The browser drops its own copy on the same event.
                    while matches!(
                        self.rows.last().map(|view| &view.row),
                        Some(super::MessageRow::Content { .. }) | Some(super::MessageRow::Thinking { .. })
                    ) {
                        self.rows.pop();
                    }
                    // Tool-call argument deltas are composing, not rows: the failed attempt's are
                    // spent too (the assembled calls land only at the round's finish).
                    self.composing.clear();
                }
                self.retry = Some(super::RetryView { attempt: *attempt, delay_ms: *delay_ms, error: error.clone() });
            }
        }
        // Stamp the rows this event folded with the sequence they belong to: a live row has no log
        // node of its own, so it takes the log's tail — the position it occupies in the conversation
        // (and the cursor a window is cut against). An event may also *remove* rows (a retried
        // attempt's partial answer), so the start is clamped: `added_at` can be past the new end.
        let seq = self.current_seq();
        let from = added_at.min(self.rows.len());
        for view in self.rows[from..].iter_mut() {
            view.seq = seq;
        }
        let _ = self.events.send(event.clone());
        // …and, when the stream has moved enough to be worth reporting, the rate that follows
        // from it (the tracker throttles: a display metric must not ride on every token).
        if let Some(rate) = self.pending_rate.take() {
            let _ = self.events.send(SessionEvent::StreamRate {
                tokens_per_second: rate.tokens_per_second,
                tokens: rate.tokens,
                exact: rate.exact,
            });
        }
    }

    /// Count the characters of a streamed delta towards the throughput measurement.
    ///
    /// The measurement to emit is parked rather than sent here: the caller broadcasts the delta
    /// itself right after [`SessionEngine::record`] returns, and the rate should arrive behind
    /// the text it describes.
    fn note_streamed(&mut self, text: &str) {
        let chars = text.chars().count() as u64;
        if let Some(rate) = self.throughput.note(chars, self.now_ms()) {
            self.pending_rate = Some(rate);
        }
    }

    /// The throughput clock: the engine's injectable `Clock` in milliseconds, so a rate needs
    /// no second time source and the tests can advance time deliberately.
    fn now_ms(&self) -> u64 {
        self.clock.now_utc().timestamp_millis() as u64
    }

    /// The current instant, from this session's (injectable) clock.
    ///
    /// The system prompt's date line is composed once per turn by `harness-core`, and it has to
    /// agree with the temporal anchor about what "now" is — so both read this one clock, and a
    /// test can pin the date instead of racing midnight.
    pub fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        self.clock.now_utc()
    }

    // --- View (router reads the derived transcript + surface) ------------------

    /// The derived transcript the agent consumes (system prompt excluded).
    pub fn resolve(&self) -> Vec<harness_client::api::Message> {
        self.log.resolve()
    }

    /// The ordered visible node sequence numbers (compacted ranges render as
    /// `<compacted-summary>`).
    pub fn surface(&self) -> harness_surface::Surface {
        self.log.surface()
    }

    /// The raw event log, for persistence.
    pub fn events(&self) -> &[Event] {
        self.log.events()
    }

    /// The visible rows (for the frontend snapshot).
    pub fn rows(&self) -> &[super::RowView] {
        &self.rows
    }

    /// The cumulative usage view plus its context window — the status bar's
    /// numerator/denominator. `None` when metering is absent (window 0), so the
    /// frontend can render a plain message count against older sessions.
    fn usage_view(&self) -> Option<(super::SessionUsage, u64)> {
        let context_length = self.meter.context_window();
        if context_length == 0 {
            return None;
        }
        let u = self.cumulative_usage();
        Some((
            super::SessionUsage {
                used: u.uncached_input + u.output + u.cache_read + u.cache_write,
                uncached_input: u.uncached_input,
                output: u.output,
                cache_read: u.cache_read,
                cache_write: u.cache_write,
            },
            context_length,
        ))
    }

    /// The derived [`Session`] view for `/api/session` and the websocket `init`.
    pub fn snapshot(&self) -> super::Session {
        let (usage, context_length) = match self.usage_view() {
            Some((usage, context_length)) => (Some(usage), context_length),
            None => (None, 0),
        };
        // The occupancy is computed without mutating the meter (the snapshot is a
        // `&self` view): the same envelope + transcript price the meter installs, then the
        // provider calibration the meter has observed — so the number the operator reads is the
        // provider's own count for this content, not the raw 4-characters-per-token guess.
        // The transcript the model will be sent is always the whole one: the *wire* window below
        // bounds what the browser receives, not what the next request carries.
        let messages = self.resolve();
        let pressure_tokens = self.meter.pressure_for(price_context(&self.system_prompt, &self.tool_schemas, &messages));
        // One window for both halves: the newest rows (cut back to a turn start) and the transcript
        // from the same sequence on.
        let (rows, base_seq, has_more) = self.row_window();
        // The count is over the *whole* conversation (`self.rows` is the accumulator, not the
        // window), because the reader is asking how long the conversation is.
        let message_count = message_count(&self.rows);
        super::Session {
            id: self.seed.id.clone(),
            workspace: self.seed.workspace.clone(),
            name: self.seed.name.clone(),
            model: self.seed.model.clone(),
            provider: self.seed.provider.clone(),
            created: self.seed.created.clone(),
            messages: match base_seq {
                Some(base) => self.messages_in_range(Some(base), None),
                None => messages,
            },
            rows,
            rows_base_seq: base_seq,
            rows_has_more: has_more,
            message_count,
            // A turn is open between its `TurnStart` and its `TurnEnd`, and the browser's
            // snapshot uses that to keep showing the running turn's Stop control.
            sending: self.turn_open,
            goals: self.goals.live_goals(),
            todos: self.todos.clone(),
            usage,
            inbox: super::queued_messages(&self.log.inbox()),
            inbox_held: self.log.inbox().held,
            context_length,
            pressure_tokens,
            // Live handshake state, layered on by `SessionBridge::snapshot` (the
            // engine itself holds no pending question and never disables asking).
            questions_enabled: true,
            pending_question: None,
            // Live job state, layered on by `SessionBridge::snapshot`.
            jobs: Vec::new(),
            // What the model is writing *right now* (the argument deltas of the calls it has
            // not finished). Ephemeral, but part of the snapshot: a browser that connects
            // mid-composition sees the tokens that already streamed.
            composing: self.composing.clone(),
            // The compaction checkpoint being written (or just written), so a browser that
            // connects while the context is being compressed sees the pass, and what it has
            // produced so far, instead of a transcript that has simply stopped moving.
            compaction: (!self.compaction_stream.text.is_empty()
                || !self.compaction_stream.thinking.is_empty()
                || self.compaction_stream.active)
            .then(|| self.compaction_stream.clone()),
            // The provider request being retried, for the same reason: a browser that connects during a
            // wait must show *retrying*, not a frozen turn.
            retry: self.retry.clone(),
            // The streaming rate, so a browser that connects mid-stream shows it at once —
            // and, after the turn, how fast the last reply was written.
            stream_rate: self.throughput.last().map(|rate| super::StreamRateView {
                tokens_per_second: rate.tokens_per_second,
                tokens: rate.tokens,
                exact: rate.exact,
            }),
        }
    }

    /// The presentation metadata of every tool result in the log, by call id (the last one wins).
    fn tool_meta_by_call(&self) -> HashMap<String, serde_json::Value> {
        let mut out: HashMap<String, serde_json::Value> = HashMap::new();
        for event in self.log.events() {
            if let Event::ToolResult { tool_call_id, meta: Some(meta), .. } = event {
                out.insert(tool_call_id.clone(), meta.clone());
            }
        }
        out
    }

    /// Rebuild the visible rows from the resolved transcript.
    ///
    /// The engine folds live deltas incrementally as a turn streams, but a log
    /// restore only reconstructs the durable transcript — leaving `rows` empty.
    /// This derives the baseline rows so a reloaded session shows its full
    /// conversation. The engine fold and the log append are the same nodes, so a
    /// session driven after boot simply appends to this baseline.
    pub fn rows_from_messages(&mut self) {
        self.rows = self.build_rows(0, None);
    }

    /// The **tail window** of the visible conversation: the last [`INITIAL_ROWS`] rows, cut back to
    /// the start of a turn.
    ///
    /// Returns the window, the sequence of its first row (the cursor an older page ends at; `None`
    /// when the window holds the whole conversation), and whether older rows exist.
    pub fn row_window(&self) -> (Vec<super::RowView>, Option<SeqNo>, bool) {
        let start = window_start(&self.rows, INITIAL_ROWS);
        if start == 0 {
            return (self.rows.clone(), None, false);
        }
        let base = self.rows[start].seq;
        (self.rows[start..].to_vec(), Some(base), true)
    }

    /// One **older page**: the rows of the log that end just before `before_seq`, at least
    /// [`PAGE_ROWS`] deep, cut back to the start of a turn — with the transcript slice beside them.
    ///
    /// `None` when nothing older exists. The rows are re-derived from the log (settled history), so
    /// the page joins the window exactly at the cursor.
    pub fn page_before(&self, before_seq: SeqNo, max_rows: usize) -> Option<super::Page> {
        let all = self.build_rows(0, Some(before_seq));
        if all.is_empty() {
            return None;
        }
        let start = window_start(&all, max_rows);
        let rows = all[start..].to_vec();
        let base = rows[0].seq;
        let messages = self.messages_in_range(Some(base), Some(before_seq));
        Some(super::Page { rows, messages, base_seq: base, has_more: start > 0, message_count: message_count(&self.rows) })
    }

    /// The transcript messages whose node sequence lies in `[lo, hi)` (`None` = unbounded).
    ///
    /// The snapshot's `messages` is windowed with its rows, so a long session's payload is bounded on
    /// both halves; the paging endpoint returns the older slices.
    fn messages_in_range(&self, lo: Option<SeqNo>, hi: Option<SeqNo>) -> Vec<harness_client::api::Message> {
        let in_range = |seq: SeqNo| lo.is_none_or(|start| seq >= start) && hi.is_none_or(|end| seq < end);
        self.resolve()
            .into_iter()
            .zip(self.expanded_node_seqs())
            .filter(|(_, seq)| in_range(*seq))
            .map(|(message, _)| message)
            .collect()
    }

    /// The surface's node sequence numbers, widened so that one entry pairs with each **resolved
    /// message**: `resolve()` emits one message per visible node, except a prune node, which emits
    /// one per pruned tool it carries.
    fn expanded_node_seqs(&self) -> Vec<SeqNo> {
        let width_of = |event: &Event| match event {
            Event::CompactionPrune { pruned, .. } => pruned.len().max(1),
            _ => 1,
        };
        let widths: HashMap<SeqNo, usize> = self.log.events().iter().map(|event| (event.seq(), width_of(event))).collect();
        let mut seqs: Vec<SeqNo> = Vec::new();
        for seq in self.log.surface().seqs() {
            for _ in 0..widths.get(seq).copied().unwrap_or(1) {
                seqs.push(*seq);
            }
        }
        seqs
    }

    /// The visible rows the **log** produces for the sequence range `[lo, hi)` (`hi: None` = the
    /// end), oldest first.
    ///
    /// This is the builder a restored session uses, and the one an older page is cut from: a page is
    /// settled history, so re-deriving it from the log gives exactly the rows the window would have
    /// held there. The live accumulator (`self.rows`) is not consulted — it also carries rows for
    /// events with no node of their own (a streaming reply, a stopped turn), which belong to the
    /// tail window and never to a page.
    fn build_rows(&self, lo: SeqNo, hi: Option<SeqNo>) -> Vec<super::RowView> {
        let in_range = |seq: SeqNo| seq >= lo && hi.is_none_or(|end| seq < end);
        // The **conversation**, not the model's transcript: this is the log's own node stream
        // (`EventLog::history`), where a node a compaction shadowed is still present with the
        // content it was written with. `resolve()` — the transcript the next request carries — is
        // what `messages_in_range` windows, and using it here was the bug behind a restarted
        // session losing everything a compaction pass had summarized: the reader's conversation is
        // a record, and a pass rewrites the *context*, never the record.
        let history = self.log.history();
        let mut placed: Vec<(SeqNo, MessageRow)> = history
            .iter()
            .filter(|(seq, _)| in_range(*seq))
            .filter_map(|(seq, message)| row_for_message(message).map(|row| (*seq, row)))
            .collect();
        // A restored tool row takes its presentation metadata back from the log event that carried
        // it (the tool message itself never holds it), which is what keeps an edit's diff card on
        // screen after a reload.
        let tool_meta = self.tool_meta_by_call();
        for (_, row) in placed.iter_mut() {
            if let MessageRow::ToolResult { call_id, meta, .. } = row {
                *meta = tool_meta.get(call_id).cloned();
            }
        }

        // Interleave the durable thinking phases at their sequence positions, so a restored
        // conversation shows the same reasoning in the same order it streamed — including inside a
        // range a pass later summarized, because the reader watched that reasoning too.
        for event in self.log.events() {
            if let Event::AssistantThinking { seq, text } = event {
                if !in_range(*seq) {
                    continue;
                }
                placed.push((*seq, MessageRow::Thinking { id: super::next_row_id(), text: text.clone() }));
            }
        }

        // The system-prompt frames: each `RequestHeader` recorded *inside a turn* is a
        // prompt injection the browser should see. The header the engine writes at
        // construction describes an envelope no request has carried yet (it is the
        // deployment's configured prompt, before the first turn composes the tool and
        // workspace parts), so it is skipped — otherwise every restored session would open
        // with a prompt row no request ever sent.
        let first_turn_start = self.log.events().iter().find_map(|event| match event {
            Event::TurnStart { seq, .. } => Some(*seq),
            _ => None,
        });
        if let Some(first) = first_turn_start {
            for event in self.log.events() {
                if let Event::RequestHeader { seq, system_prompt, .. } = event {
                    if *seq > first && in_range(*seq) {
                        placed.push((*seq, MessageRow::SystemPrompt { id: super::next_row_id(), text: system_prompt.clone() }));
                    }
                }
            }
        }

        placed.sort_by_key(|(seq, _)| *seq);
        placed.into_iter().map(|(seq, row)| super::RowView::at(seq, row)).collect()
    }

    /// Append one contiguous thinking phase to the durable log (metadata; the live
    /// row is folded separately by [`SessionEngine::record`]). Restoring a session
    /// re-interleaves these into the visible rows.
    pub fn append_thinking(&mut self, text: String) {
        self.log.append_assistant_thinking(text);
    }

    /// The session's live goals as views, oldest-first (surfaced by `/api/goals` and
    /// the frontend snapshot).
    ///
    /// Finished (`Complete`) goals are **excluded**: once a goal completes it is no
    /// longer work, so it disappears from the API and the UI. The event log keeps its
    /// history (see [`harness_goals::GoalSystem::live_goals`]).
    pub fn goals(&self) -> Vec<GoalView> {
        self.goals.live_goals()
    }

    /// The sequence a **live** row belongs to: the log's tail (an event with no node of its own — a
    /// stopped turn, an error — belongs to the turn that was running).
    fn current_seq(&self) -> SeqNo {
        self.log.events().last().map(|event| event.seq()).unwrap_or(0)
    }

    /// A shared handle to this engine's [`GoalSystem`]. The goal tools resolve the
    /// session's goal registry through this (see [`crate::SessionBridge::goals_system`]).
    pub fn goals_system(&self) -> GoalSystem {
        self.goals.clone()
    }

    // --- Todos (the agent's task list) -----------------------------------------

    /// Whether a turn is open right now — the flag the snapshot calls `sending`.
    ///
    /// It has its own accessor because the sidebar asks it for **every** session on every poll, and
    /// [`SessionEngine::snapshot`] answers by cloning the visible conversation: "is this session
    /// working?" must not cost a copy of what it is working on.
    pub fn sending(&self) -> bool {
        self.turn_open
    }

    /// The agent's current task list (the `todos` projection), as the UI shows it.
    pub fn todos(&self) -> &[TodoItem] {
        &self.todos
    }

    /// Replace the session's task list with one `todo_write` snapshot.
    ///
    /// This is the only writer. It enforces the durable-log invariant that a
    /// `todo/write` event only ever lands inside an open turn (spec §5.2), appends the
    /// whole list to the log, updates the projection, and broadcasts it so a connected
    /// UI updates without polling.
    pub fn write_todos(&mut self, todos: Vec<TodoItem>) -> Result<usize, super::TodoInvariantError> {
        if !self.turn_open {
            return Err(super::TodoInvariantError::OutsideTurn);
        }
        // A malformed snapshot must never reach the log: validate it with the same
        // companion the replay invariant uses (structure / trimming / duplicates; the
        // parallel policy is deliberately not re-applied to history).
        harness_todo_tools::validate_logged_todos(&todos).map_err(super::TodoInvariantError::Malformed)?;
        let seq = self.log.append_todo_write(todos.clone());
        self.todos = todos.clone();
        let _ = self.events.send(SessionEvent::Todos { todos });
        Ok(seq as usize)
    }

    // --- Workspace instructions (the `AGENTS.md` family) ------------------------

    /// Inject the durable instruction baseline when it is missing from the surface
    /// or was recorded under a different policy. Returns whether one was appended.
    pub fn ensure_instruction_baseline(&mut self) -> bool {
        match self.context.ensure_instruction_baseline(&mut self.log) {
            Some(text) => {
                self.record(&SessionEvent::Instructions { text });
                true
            }
            None => false,
        }
    }

    /// Record a path the agent's `read`/`write`/`edit` tools touched, so the next
    /// reconciliation probes the directories it crossed.
    pub fn note_touched_file(&mut self, path: impl Into<std::path::PathBuf>) {
        self.context.note_instruction_touch(path);
    }

    /// Probe the crossed directories and append the set/replace/remove delta, if any.
    pub fn reconcile_instructions(&mut self) -> bool {
        match self.context.reconcile_instructions(&mut self.log) {
            Some(text) => {
                self.record(&SessionEvent::Instructions { text });
                true
            }
            None => false,
        }
    }

    /// The runtime's instruction baseline identity, when instructions are loaded.
    pub fn instruction_identity(&self) -> Option<&str> {
        self.context.instruction_identity()
    }

    /// How many instruction files the session currently has loaded.
    pub fn tracked_instructions(&self) -> usize {
        self.context.tracked_instructions()
    }

    // --- Metering --------------------------------------------------------------

    /// The tool schemas JSON of the last request envelope.
    pub fn tool_schemas(&self) -> &str {
        &self.tool_schemas
    }

    /// The current system prompt.
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// This session's last model (may be `None`).
    pub fn model(&self) -> Option<String> {
        self.seed.model.clone()
    }

    /// This session's uuid.
    pub fn id(&self) -> String {
        self.seed.id.clone()
    }

    /// The turn counter (the turn the next [`Event::TurnStart`] will carry).
    pub fn turn(&self) -> u64 {
        self.turn
    }

    /// Record the last model this session was used with.
    pub fn set_model(&mut self, model: Option<String>) {
        self.seed.model = model;
    }

    /// The provider this session's model is served by (may be `None`).
    pub fn provider(&self) -> Option<String> {
        self.seed.provider.clone()
    }

    /// Record the provider this session's model is served by.
    pub fn set_provider(&mut self, provider: Option<String>) {
        self.seed.provider = provider;
    }

    /// Subscribe a new websocket connection to this session's event stream.
    pub fn events_rx(&self) -> tokio::sync::broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    /// How many live subscribers this session's event stream has — i.e. how many
    /// browsers are attached. `0` means there is nobody to answer a question, which
    /// is the `ask_user_question` tool's `NO_PROVIDER` condition.
    pub fn subscriber_count(&self) -> usize {
        self.events.receiver_count()
    }

    /// Recompute the context price from the current envelope + transcript, and
    /// broadcast a `ContextPressure` change if it moved.
    pub fn update_context(&mut self, system_prompt: &str, tool_schemas: &str, messages: &[harness_client::api::Message]) {
        self.system_prompt = system_prompt.to_string();
        self.tool_schemas = tool_schemas.to_string();
        self.meter.update_context(system_prompt, tool_schemas, messages);
        self.emit_pressure();
    }

    /// Re-price the prompt-side context from the engine's own envelope and its
    /// current transcript.
    ///
    /// The context price is the numerator of the Context Pressure Projection, so
    /// it must track the conversation as it grows. Appending a node folds nothing
    /// (only a shadowing replace does, via the O(1) Shadow-Price fold), so every
    /// pressure decision calls this first: without it a fresh session's price
    /// stays at its initial value and compaction can never trigger.
    pub fn refresh_context_price(&mut self) {
        let messages = self.resolve();
        self.meter.update_context(&self.system_prompt, &self.tool_schemas, &messages);
    }

    /// Rename the session.
    ///
    /// The name is part of the engine's seed, which is what a snapshot reports and what every later
    /// save writes back into the session's file. A rename that touched only the file therefore looked
    /// right until the session did anything at all: the next persisted round put the old name back,
    /// and the panel showed it again on the next refresh.
    pub fn rename(&mut self, name: &str) {
        self.seed.name = name.to_string();
    }

    /// Set the context window the pressure projection is measured against.
    ///
    /// The orchestrator calls this per turn with the window resolved for the
    /// session's current model (an operator-forced size, else a saved
    /// `models-settings.yml` entry, else the built-in default), so changing a
    /// model's configured size takes effect on its next turn.
    pub fn set_context_window(&mut self, window: u64) {
        self.meter.set_context_window(window);
        self.emit_pressure();
        // The window is the status bar's denominator: a model/settings change must
        // reach the UI without waiting for the next committed response.
        self.emit_usage();
    }

    /// Replace the system prompt this session logs, prices and sends.
    ///
    /// The operator can change the prompt from the settings modal, and the drive loop
    /// reads the current one at the start of every turn — so the session's own copy has to
    /// follow, or the occupancy meter, the compaction envelope and the persisted
    /// `RequestHeader` would all keep pricing a prompt the model no longer receives. The
    /// new envelope is appended (the *latest* header is the one replay and compaction
    /// read), and the context is re-priced against it.
    pub fn set_system_prompt(&mut self, prompt: String) {
        if prompt == self.system_prompt {
            return;
        }
        self.system_prompt = prompt;
        self.log.append_request_header(&self.system_prompt, &self.tool_schemas);
        // …and a visible row, so the browser sees the injection (the prompt is prepended to
        // every request and never stored in the transcript, so this row is the only trace
        // the conversation has of it).
        self.record(&SessionEvent::SystemPrompt { text: self.system_prompt.clone() });
        let messages = self.resolve();
        self.meter.update_context(&self.system_prompt, &self.tool_schemas, &messages);
        self.emit_pressure();
        self.emit_usage();
    }

    /// Replace the tool schemas this session prices and logs, re-measuring the context.
    ///
    /// The tool registry can change **after** an engine is built — MCP servers connect
    /// asynchronously and publish or withdraw their tools — while the engine captured the schema
    /// string at construction. The drive loop hands it the schemas that are about to go on the
    /// wire, so the persisted `RequestHeader`, the occupancy meter and the compaction trigger all
    /// price the envelope the model really receives.
    pub fn set_tool_schemas(&mut self, tool_schemas: String) {
        if tool_schemas == self.tool_schemas {
            return;
        }
        self.tool_schemas = tool_schemas;
        self.refresh_context_price();
        self.emit_pressure();
    }

    /// Record an in-flight request's usage (Anchor-and-Delta anchor point).
    pub fn observe_usage(&mut self, usage: Option<&harness_client::api::Usage>) {
        self.active_usage = usage.cloned();
        if let Some(u) = usage {
            self.meter.observe_usage(u);
        }
        // The response ended, so the provider's own output count over the window the stream
        // actually took is the *exact* generation rate — the one number that is not an
        // estimate, and the one worth keeping for the status bar. A provider that reports no
        // usage (or a reply too short to divide by) leaves the estimate standing instead.
        if let Some(rate) = self.throughput.finish(usage.map(|u| u.completion_tokens)) {
            let _ = self.events.send(SessionEvent::StreamRate {
                tokens_per_second: rate.tokens_per_second,
                tokens: rate.tokens,
                exact: rate.exact,
            });
        }
    }

    /// Fold the in-flight usage into the cumulative projection (once per response)
    /// and record it in the log so a reload reconstructs the same totals.
    ///
    /// Broadcasting the new totals is what keeps the frontend's status bar live
    /// while a turn runs: without it the numerator only ever arrived in the
    /// websocket `init` snapshot and stayed stale until a reload.
    pub fn commit_usage(&mut self) {
        self.meter.commit_usage();
        if let Some(usage) = self.active_usage.take() {
            self.log.append_usage_commit(usage);
        }
        // Re-price before broadcasting: the occupancy the status bar reads must be
        // the transcript as it now stands, not the price installed before the round
        // appended to it.
        self.refresh_context_price();
        self.emit_pressure();
        self.emit_usage();
    }

    /// The cumulative usage projection.
    pub fn cumulative_usage(&self) -> UsageProjection {
        self.meter.cumulative_usage()
    }

    /// Whether the current context pressure meets the compaction trigger threshold.
    ///
    /// Re-prices first so the answer reflects the transcript as it stands — see
    /// [`SessionEngine::refresh_context_price`].
    pub fn over_pressure(&mut self) -> bool {
        self.refresh_context_price();
        self.compaction.over_pressure(&self.meter)
    }

    /// How many times one turn may recover from a provider-overflow refusal (the compaction
    /// policy's budget). The drive loop reads it before it starts, so the retry is bounded even
    /// though the engine is not held across the loop.
    pub fn max_overflow_retries(&self) -> u32 {
        self.compaction.policy().max_overflow_retries
    }

    /// The context occupancy snapshot (window, pressure, projected tokens, breakdown).
    pub fn occupancy(&mut self) -> Occupancy {
        // The headline pressure must match the transcript it is reported for.
        self.refresh_context_price();
        let pressure = self.meter.context_pressure();
        let messages = self.resolve();
        Occupancy {
            context_window: pressure.context_window,
            pressure_tokens: pressure.current_tokens,
            projected_tokens: pressure.projected_tokens,
            breakdown: OccupancyBreakdown {
                system_prompt: price_text(&self.system_prompt),
                tool_schemas: price_text(&self.tool_schemas),
                conversation: price_context("", "", &messages),
            },
        }
    }

    // --- Context injection (orchestrator calls at the right lifecycle point) ---

    /// Project dynamic runtime telemetry onto the surface and return whether a
    /// message was injected. `current` is the telemetry to diff against; a change
    /// injects a `<compacted-summary>`-free snapshot user message.
    pub fn project_dynamic(&mut self, current: Option<String>) -> bool {
        let changed = self.context.project_dynamic(&mut self.log, current);
        if changed {
            self.emit_pressure();
        }
        changed
    }

    /// Anchor a step boundary with the engine's clock, injecting the temporal user
    /// message on every step after the first (never on the first step). This
    /// keeps the model's sense of the wall-clock time between steps, which
    /// otherwise drifts.
    pub fn anchor_step(&mut self) -> bool {
        let Some(text) = self.context.anchor_step(&mut self.log, self.turn, self.step, &*self.clock) else {
            return false;
        };
        // The anchor is a *user* node in the transcript, so the model reads it — and the
        // browser has to see it too: the details view is an audit of what the model was
        // given, and without this it would only show the frames a *restore* folds from the
        // log (which is where they used to come from).
        self.record(&SessionEvent::UserMessage { text, images: Vec::new() });
        self.emit_pressure();
        true
    }

    // --- Compaction ------------------------------------------------------------

    /// Run one compression pass when the context is over pressure: emit
    /// `CompactionStart`, run the engine (which holds the lock and emits a matching
    /// `CompactionEnd`), then broadcast the compaction lifecycle events it recorded.
    /// Returns `CompactionError::Busy` if a compaction is already in flight.
    pub fn run_compaction(&mut self, turn: u64) -> Result<CompactionOutcome, CompactionError> {
        // The trigger reads the meter's context price, so make it reflect the
        // transcript as it stands now — it grew since the last pass.
        self.refresh_context_price();
        // The compaction engine owns the lifecycle lock: it announces
        // `CompactionStart` in Stage 2 and `CompactionEnd` on completion. We must
        // NOT pre-announce a start here — Stage 2 takes that same lock, and an
        // already-held lock would make it refuse with `Busy` (silently disabling
        // compaction). We hand it the log and broadcast what it records.
        let outcome = self.compaction.run(&mut self.log, &mut self.meter, self.summarizer.as_ref(), turn);

        // Broadcast any compaction lifecycle events the engine recorded during the
        // pass (start / prune / summary / end), so the frontend can render a live
        // status. Only events recorded since the previous run are broadcast.
        self.emit_compaction_events();

        // The context changed; re-measure pressure.
        self.emit_pressure();

        outcome
    }

    /// Begin a compression pass: Stage 1, and Stage 2's *plan* (the compaction lock is held from
    /// here until [`SessionEngine::finish_compaction`] or [`SessionEngine::abort_compaction`]).
    ///
    /// Fast by construction — it never calls a model — so the caller can hold this engine's lock
    /// only for the planning and then make the summarization call with the lock released. That is
    /// the whole point of the split: a summary can take minutes, and an engine lock held across it
    /// stops every other reader (in the harness: the HTTP API the browser talks to).
    pub fn begin_compaction(&mut self, turn: u64) -> Result<Option<CompactionPlan>, CompactionError> {
        self.begin_compaction_with_force(turn, false)
    }

    /// [`SessionEngine::begin_compaction`] with the threshold check bypassed.
    ///
    /// The drive loop calls this after the provider refused a request as too large: the heuristic
    /// pressure may say the context fits while the real tokenizer disagrees, so the provider's
    /// refusal has to be able to start a pass on its own. Everything else — the lock, the plan, the
    /// split summarization call — is identical.
    pub fn begin_compaction_forced(&mut self, turn: u64) -> Result<Option<CompactionPlan>, CompactionError> {
        self.begin_compaction_with_force(turn, true)
    }

    fn begin_compaction_with_force(&mut self, turn: u64, force: bool) -> Result<Option<CompactionPlan>, CompactionError> {
        self.refresh_context_price();
        // A new pass starts from an empty checkpoint view: whatever the previous one wrote has
        // been committed (or abandoned) and must not be mixed into this one.
        self.compaction_stream = super::CompactionView { active: true, ..Default::default() };
        let prep = if force {
            self.compaction.prepare_forced(&mut self.log, &mut self.meter, turn)
        } else {
            self.compaction.prepare(&mut self.log, &mut self.meter, turn)
        };
        // Say what the decision was actually made on. The pressure the operator reads is the
        // *calibrated* count, and it moves between the snapshot and the next turn's first step
        // (the step boundary injects the temporal anchor, and the provider recalibrates the ratio
        // each response), so the number a compaction fired at is worth having in the log.
        if let Ok(ref prepared) = prep {
            if prepared.plan.is_some() {
                harness_log::info(
                    "harness-httpd",
                    format!(
                        "compaction triggered: pressure={} window={} threshold={} force={force}",
                        self.meter.pressure_tokens(),
                        self.meter.context_window(),
                        (self.compaction.policy().threshold_ratio * self.meter.context_window() as f64) as u64,
                    ),
                );
            }
        }
        // The pass may end right here (Stage 1 alone brought the context back under pressure, so
        // there is no summarization call to watch). Mark it done rather than leaving the UI
        // showing a compaction that is not running.
        if !matches!(prep, Ok(ref prep) if prep.plan.is_some()) {
            self.compaction_stream.active = false;
        }
        // Stage 1 (and the lock announcement) happened here: broadcast it and re-measure now, so
        // the UI shows "compacting…" for the *whole* pass rather than only after it finished.
        self.emit_compaction_events();
        self.emit_pressure();
        prep.map(|prep| prep.plan)
    }

    /// Note a fragment of the checkpoint the summarizer is writing, and broadcast it.
    ///
    /// The caller is the drive loop, streaming the summarization call with the engine lock
    /// released (it takes it only for the length of this call). The accumulated text is what the
    /// snapshot exposes, so a browser that reconnects mid-call sees the checkpoint so far; the
    /// fragment is broadcast so a connected one sees it grow. Bounded, because this is display
    /// state: a runaway summarizer must not grow the harness's memory.
    pub fn note_compaction_progress(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        const MAX_CHARS: usize = 32_768;
        let room = MAX_CHARS.saturating_sub(self.compaction_stream.text.len());
        if room == 0 {
            return;
        }
        self.compaction_stream.text.extend(text.chars().take(room));
        self.compaction_stream.active = true;
        self.record(&SessionEvent::CompactionProgress { text: text.to_string() });
    }

    /// Note a fragment of the summarizer's reasoning, and broadcast it.
    ///
    /// Deliberately separate from the checkpoint: the reasoning phase is what makes a reasoning
    /// model's compaction look frozen, and it must not be mistaken for the checkpoint text.
    pub fn note_compaction_thinking(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        const MAX_CHARS: usize = 32_768;
        let room = MAX_CHARS.saturating_sub(self.compaction_stream.thinking.len());
        if room == 0 {
            return;
        }
        self.compaction_stream.thinking.extend(text.chars().take(room));
        self.compaction_stream.active = true;
        self.record(&SessionEvent::CompactionThinking { text: text.to_string() });
    }

    /// Commit a prepared plan's summary (the second half of the split pass).
    ///
    /// The live view is **live**: it is dropped here, the moment the pass ends. Leaving the
    /// checkpoint on screen looked harmless — it is worth reading — but it is not: the strip above
    /// the composer kept announcing a compaction that had already finished, so the ordinary
    /// "deep diving…" feedback never came back for the rest of the turn, and the Composing tab
    /// kept a finished pass in a panel meant to show only what is being written *now*. The
    /// committed checkpoint is a context node; the audit of it is the `CompactionSummary` event.
    pub fn finish_compaction(&mut self, plan: CompactionPlan, summarization: Summarization) -> Result<(), CompactionError> {
        let outcome = self.compaction.commit(&mut self.log, &mut self.meter, plan, summarization);
        self.compaction_stream = super::CompactionView::default();
        self.emit_compaction_events();
        self.emit_pressure();
        outcome
    }

    /// Abandon a prepared plan: the model call failed, or the turn was stopped while it ran.
    /// Nothing is shadowed, and the compaction lock is released so a later pass can try again.
    pub fn abort_compaction(&mut self, plan: CompactionPlan, reason: &str) {
        self.compaction.abort(&mut self.log, plan, reason);
        self.compaction_stream = super::CompactionView::default();
        self.emit_compaction_events();
        self.emit_pressure();
    }

    /// Broadcast the compaction lifecycle events the engine recorded since the
    /// previous call (`CompactionStart`/`CompactionPrune`/`CompactionSummary`/
    /// `CompactionEnd`), so the frontend can render a live status.
    fn emit_compaction_events(&mut self) {
        // Only broadcast events recorded since the last emit (each lifecycle event
        // must be announced exactly once, even though this runs every step).
        let start = self.last_compaction_emit_len;
        // Snapshot the new events first so the borrow on `self.log` ends before
        // `record` needs `&mut self`.
        let events: Vec<Event> = self.log.events()[start..].to_vec();
        self.last_compaction_emit_len = self.log.events().len();
        for e in events {
            match e {
                Event::CompactionStart { .. } => {
                    self.record(&SessionEvent::CompactionStart);
                }
                Event::CompactionPrune { shadowed_price, .. } => {
                    self.record(&SessionEvent::CompactionPrune {
                        shadowed_price,
                        pruned: pruned_info(&e),
                    });
                }
                Event::CompactionSummary { ref summary, shadowed_price, .. } => {
                    self.record(&SessionEvent::CompactionSummary {
                        range: summary.range,
                        text: summary.text.clone(),
                        provider: summary.provider.clone(),
                        model: summary.model.clone(),
                        max_tokens: summary.max_tokens,
                        shadowed_price,
                    });
                }
                Event::CompactionEnd { error, .. } => {
                    self.record(&SessionEvent::CompactionEnd { error });
                }
                _ => {}
            }
        }
    }

    // --- Pressure broadcast ----------------------------------------------------

    fn emit_pressure(&mut self) {
        let p = self.meter.context_pressure();
        if Some(p) != self.last_pressure {
            self.last_pressure = Some(p);
            let _ = self.events.send(SessionEvent::ContextPressure {
                pressure_ratio: p.pressure_ratio,
                projected_tokens: p.projected_tokens,
                current_tokens: p.current_tokens,
                context_window: p.context_window,
            });
        }
    }

    // --- Usage broadcast -------------------------------------------------------

    /// Push the cumulative usage (and its context window) to the live stream. The
    /// status bar's numerator/denominator then move with the turn instead of only
    /// being correct at websocket-connect time.
    fn emit_usage(&mut self) {
        if let Some((usage, context_length)) = self.usage_view() {
            let _ = self.events.send(SessionEvent::Usage { usage, context_length });
        }
    }
}

/// Rebuild an [`ImageAttachment`] from an image part of a resolved message, used when a log
/// restore re-folds the visible rows. A data URL carries no file to reference, so those are
/// skipped (a resolved transcript's image parts are file references).
fn attachment_from_part(part: &harness_client::api::ImagePart) -> Option<ImageAttachment> {
    match part {
        harness_client::api::ImagePart::File { path, media_type, width, height, bytes } => Some(ImageAttachment {
            path: path.to_string_lossy().into_owned(),
            name: path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            media_type: media_type.clone(),
            width: *width,
            height: *height,
            bytes: *bytes,
        }),
        harness_client::api::ImagePart::DataUrl(_) => None,
    }
}

/// Assemble the [`ToolCallInfo`] list (index + name/args) for a [`ToolCall`] batch.
fn tool_call_info(calls: &[harness_client::api::ToolCall]) -> Vec<ToolCallInfo> {
    calls
        .iter()
        .enumerate()
        .map(|(i, call)| {
            let mut info = ToolCallInfo::from(call);
            info.index = i;
            info
        })
        .collect()
}

/// Fold one transcript [`Message`] into the single visible [`MessageRow`] that
/// represents it, used to rebuild rows after a log restore. Returns `None` for
/// messages that have no visible row (system prompts, or empty assistant nodes).
fn row_for_message(message: &Message) -> Option<MessageRow> {
    match message.role.as_str() {
        // A restored transcript carries the injected instruction frames as ordinary
        // user nodes; fold them into the same row a live injection produced.
        "user" => {
            let text = message.content.clone().unwrap_or_default();
            if harness_context::is_instruction_message(&text) {
                Some(MessageRow::Instructions { id: super::next_row_id(), text })
            } else {
                // A restored user message rebuilds its attachment references from the image parts
                // the resolution produced, so a reload keeps rendering the pictures.
                let images = message.images.iter().filter_map(attachment_from_part).collect();
                Some(MessageRow::User { id: super::next_row_id(), text, images })
            }
        }
        "assistant" => match (message.content.as_deref(), message.tool_calls.as_deref()) {
            // An assistant node carrying tool calls is authoritative for its row.
            (_, Some(calls)) => Some(MessageRow::ToolCalls {
                id: super::next_row_id(),
                tool_calls: calls.iter().map(ToolCallInfo::from).collect(),
            }),
            (Some(text), None) if !text.trim().is_empty() => Some(MessageRow::Content {
                id: super::next_row_id(),
                text: message.content.clone().unwrap_or_default(),
            }),
            _ => None,
        },
        "tool" => Some(MessageRow::ToolResult {
            id: super::next_row_id(),
            call_id: message.tool_call_id.clone().unwrap_or_default(),
            content: message.content.clone().unwrap_or_default(),
            // Filled in from the log by `rows_from_messages`: a tool message the model reads
            // carries no metadata.
            meta: None,
        }),
        _ => None,
    }
}

/// A serialized view of a pruned tool (for the websocket), mirroring
/// `harness_surface::PrunedTool`'s public fields.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PrunedToolInfo {
    /// The tool-call id that was pruned.
    pub tool_call_id: String,
    /// The truncated tool-result content (first/last 1000 code points + marker).
    pub content: String,
}

/// The pruned-tool summary list for a [`SessionEvent::CompactionPrune`].
fn pruned_info(e: &Event) -> Vec<PrunedToolInfo> {
    match e {
        Event::CompactionPrune { pruned, .. } => pruned
            .iter()
            .map(|p| PrunedToolInfo {
                tool_call_id: p.tool_call_id.clone(),
                content: p.content.clone(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A human-readable label for a [`TurnEndReason`], broadcast with `TurnEnd`.
fn reason_label(reason: &TurnEndReason) -> String {
    match reason {
        TurnEndReason::Completed => "finished".to_string(),
        TurnEndReason::Aborted => "stopped".to_string(),
        TurnEndReason::Blocked => "blocked".to_string(),
        TurnEndReason::MaxTokens => "max-tokens".to_string(),
    }
}

/// How a session's summarizer is built.
///
/// Production summarizes through the harness's own client; a deployment with no client (the
/// default bridge, and most tests) gets the stub, whose empty answer the engine refuses rather
/// than committing an empty checkpoint.
#[derive(Clone)]
pub enum SummarizerChoice {
    /// Summarize through the session's **own provider** client, writing with the session's model.
    ///
    /// The pool resolves the transport: a session on the local llama.cpp compresses with it, and
    /// one on a remote API compresses with that — compaction follows the route, like every other
    /// request. A session with no route (or a provider that has since been deleted) summarizes
    /// with the stub, which the engine refuses rather than using to drop the head.
    Pool {
        /// The deployment's providers.
        pool: Arc<crate::provider::ProviderPool>,
    },
    /// No model call (tests, and any bridge built without a provider pool).
    Stub,
}

/// The production summarizer: a real model call over the harness's own client.
///
/// Compaction's [`Summarizer`] trait is synchronous (the compaction algorithm is synchronous and
/// runs on a step boundary inside the drive task), so this bridges to the async client exactly the
/// way the goal decider does: capture the runtime handle and `block_in_place` around the nested
/// `block_on`, which is legal because `block_in_place` hands this worker's other tasks to another
/// thread first. It runs at most once per compaction, and the engine holds the compaction lock, so
/// there is never more than one of these in flight for a session.
///
/// The call carries **no tools** on purpose: the summarizer is asked for prose, and the tool
/// schemas would both bloat the prompt and invite a tool call instead of a checkpoint.
pub struct ClientSummarizer {
    client: Arc<harness_client::OpenAiClient>,
    /// The model the summary is written with: the session's own. There is no fallback — a session
    /// with no model cannot run a turn, so it never reaches compaction either.
    model: String,
    handle: Option<tokio::runtime::Handle>,
}

impl ClientSummarizer {
    /// A summarizer over `client`, writing with `model`.
    pub fn new(client: Arc<harness_client::OpenAiClient>, model: String) -> Self {
        ClientSummarizer { client, model, handle: tokio::runtime::Handle::try_current().ok() }
    }
}

impl Summarizer for ClientSummarizer {
    fn summarize(&self, messages: Vec<Message>, max_tokens: u64) -> Result<harness_compaction::Summarization, String> {
        let handle = self
            .handle
            .clone()
            .ok_or_else(|| "no asynchronous runtime is available for the summarization call".to_string())?;
        let client = Arc::clone(&self.client);
        let model = self.model.clone();
        // Retried on the harness's schedule, like every other provider request; a summarizer is not a
        // turn, so there is no stop to poll and it awaits the waits (`harness_client::retry`).
        let response = tokio::task::block_in_place(|| {
            handle.block_on(Box::pin(client.chat_completion_with_retrying(
                &messages,
                Some(Vec::new()),
                Some(max_tokens),
                model.as_str(),
                harness_client::RetrySchedule::default(),
            )))
        })
        .map_err(|err| err.to_string())?;
        summarization_from(response, client.base_url().to_string(), model, max_tokens)
    }
}

/// Map a summarization response onto the engine's [`harness_compaction::Summarization`].
///
/// Pure, so the mapping (which field is the checkpoint, what the provider/model/usage are, and the
/// refusal of an answer with no text) is tested without a network. An empty answer is an error
/// rather than an empty checkpoint: the engine would otherwise shadow the head into nothing.
pub fn summarization_from(
    response: harness_client::api::ChatCompletionResponse,
    provider: String,
    model: String,
    max_tokens: u64,
) -> Result<harness_compaction::Summarization, String> {
    let choice = response.choices.first().ok_or_else(|| "the summarizer returned no choices".to_string())?;
    let text = choice.message.text().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Err("the summarizer returned no checkpoint text".to_string());
    }
    Ok(harness_compaction::Summarization { text, provider, model, max_tokens, usage: response.usage })
}

/// A no-op summarizer used only where a [`SessionBridge`] is constructed without a
/// real client (the [`Default`] bridge, and some httpd tests). It never triggers a
/// model call, and the engine refuses its empty answer before anything is shadowed —
/// so it cannot silently drop a conversation head.
pub(crate) struct StubSummarizer;

impl Summarizer for StubSummarizer {
    fn summarize(&self, _messages: Vec<Message>, _max_tokens: u64) -> Result<harness_compaction::Summarization, String> {
        Ok(harness_compaction::Summarization {
            text: String::new(),
            provider: "stub".into(),
            model: "stub".into(),
            max_tokens: 0,
            usage: None,
        })
    }
}
