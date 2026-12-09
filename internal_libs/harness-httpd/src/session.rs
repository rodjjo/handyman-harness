//! The session's value types: its snapshot, its rows, its events and the usage views.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// A named conversation within a workspace.
///
/// Holds the conversation's identity (its id, the workspace uuid, the display
/// name, the last-used model and the creation date), the OpenAI-style transcript
/// the agent consumes (`messages`, system prompt excluded) and the visible,
/// flattened rows the browser renders (`rows`). The system prompt is **not**
/// stored here — the orchestrator prepends it (from the
/// [`Config`](harness_config::Config)) when it sends a request to the agent.
/// A session's cumulative token usage — the numerator the status bar shows
/// (harness-metering's Token Usage Projection: the total tokens the session has
/// consumed end to end). The context window (`context_length`) is the denominator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionUsage {
    /// Total tokens consumed end to end.
    pub used: u64,
    /// Cumulative uncached input tokens.
    pub uncached_input: u64,
    /// Cumulative output tokens.
    pub output: u64,
    /// Cumulative cache-read tokens.
    pub cache_read: u64,
    /// Cumulative cache-write tokens.
    pub cache_write: u64,
}

/// One message pending in a session's agent inbox, as the browser sees it.
///
/// This is the scheduling decision made visible: **`queued`** waits for its own turn,
/// **`steering`** joins the running turn at its next step boundary, and **`context`** is
/// engine/tool-supplied input admitted the same way but never shown as the operator's own message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    /// Stable identity, so the UI can edit, remove, or steer exactly this message.
    pub id: String,
    /// The message text.
    pub text: String,
    /// Images attached to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    /// `queued`, `steering`, or `context`.
    pub placement: String,
}

impl QueuedMessage {
    /// Project one pending message with the placement its list implies.
    pub fn from_pending(message: &harness_surface::PendingMessage, target: harness_surface::InboxTarget) -> Self {
        let placement = match target {
            harness_surface::InboxTarget::NextTurn => "queued",
            harness_surface::InboxTarget::NextStep if message.source == harness_surface::PendingSource::User => "steering",
            harness_surface::InboxTarget::NextStep => "context",
        };
        QueuedMessage { id: message.id.clone(), text: message.text.clone(), images: message.images.clone(), placement: placement.to_string() }
    }
}

/// The inbox in the order the agent will consume it: steering before queued prompts.
pub fn queued_messages(inbox: &harness_surface::InboxState) -> Vec<QueuedMessage> {
    inbox
        .next_step
        .iter()
        .map(|message| QueuedMessage::from_pending(message, harness_surface::InboxTarget::NextStep))
        .chain(
            inbox
                .next_turn
                .iter()
                .map(|message| QueuedMessage::from_pending(message, harness_surface::InboxTarget::NextTurn)),
        )
        .collect()
}

/// The status bar's tokens-per-second measurement, as the browser sees it.
///
/// Two sources, one shape: while the model streams there is nothing from the provider to
/// divide, so the rate is a windowed estimate priced from the streamed characters (the same
/// 4-characters-per-token ratio the context meter uses); when the request finishes, the
/// provider's own output count over the window the stream took makes it `exact`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct StreamRateView {
    /// Tokens per second over the measured window.
    pub tokens_per_second: f64,
    /// Tokens in this reply: the provider's count when `exact`, else the stream estimate.
    pub tokens: u64,
    /// Whether the number is the provider's own (`completion_tokens`) rather than an estimate.
    pub exact: bool,
}

/// The persisted shape of a session — its identity, the OpenAI-style transcript it
/// consumes (the `messages` transcript), and the flattened rows the browser renders
/// (`rows`). The system prompt is **not** stored here — the orchestrator prepends it
/// (from the
/// [`Config`](harness_config::Config)) when it sends a request to the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// This conversation's uuid (`session_<id>.yaml` on disk).
    #[serde(default)]
    pub id: String,
    /// The uuid of the workspace this conversation belongs to.
    #[serde(default)]
    pub workspace: String,
    /// This conversation's display name within the workspace.
    #[serde(default)]
    pub name: String,
    /// The last model used for this conversation (may be `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The provider that model is served by (a `models-settings.yml` provider id). `provider` +
    /// `model` is the session's route; with either half missing the session cannot run a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Creation date (`YYYY-MM-DD`), kept so a persisted round-trip is stable.
    #[serde(default)]
    pub created: String,
    /// The OpenAI-style transcript the agent consumes (system prompt excluded).
    #[serde(default)]
    pub messages: Vec<Message>,
    /// The visible conversation, in order — the flattened rows the browser
    /// renders (see [`MessageRow`]), each with the log sequence it came from.
    ///
    /// This is a **window**: the last [`INITIAL_ROWS`] rows, cut back to the start of a turn. Older
    /// rows are fetched a page at a time (`GET /api/session/page`), and `rows_has_more` says whether
    /// there are any.
    #[serde(default)]
    pub rows: Vec<RowView>,
    /// The sequence of the **first** row in the window — the cursor an older page ends at. `None`
    /// when the window holds the whole conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows_base_seq: Option<SeqNo>,
    /// Whether the log holds rows older than this window.
    #[serde(default)]
    pub rows_has_more: bool,
    /// How many **messages** the whole conversation holds (see [`engine::message_count`]).
    ///
    /// The status bar's count, and it deliberately counts the *whole* conversation rather than the
    /// window: the window is what the browser happens to have loaded, and the reader is asking how
    /// long the conversation is. The browser pairs it with the count of the rows it holds, so live
    /// turns keep moving the number.
    #[serde(default)]
    pub message_count: usize,
    /// Whether a turn is in flight **right now** (between `TurnStart` and `TurnEnd`).
    ///
    /// The websocket `init` snapshot carries it, because "is this session working?" is
    /// live handshake state the event stream alone cannot answer: a browser that
    /// reconnects — or merely switches to another session and back, which closes and
    /// reopens this socket — would otherwise be told the session is idle and offer a
    /// Send button for a turn that is still streaming. `serde(default)` keeps older
    /// peers (and sessions persisted before the field) reading as idle.
    #[serde(default)]
    pub sending: bool,
    /// The session's autonomous goals (metadata, surfaced separately in the UI rather
    /// than as conversation bubbles). `serde(default)` keeps it backward-compatible
    /// with sessions persisted before the goal system existed.
    #[serde(default)]
    pub goals: Vec<GoalView>,
    /// The agent's task list (the `todo_write` projection), empty when it has not
    /// written one this turn. Metadata: it is never a conversation row.
    #[serde(default)]
    pub todos: Vec<TodoItem>,
    /// The session's cumulative token usage, when the backend is tracking metering.
    /// `None` for sessions predating metering (the status bar stays unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SessionUsage>,
    /// The messages waiting in the agent's inbox, in the order the agent will consume them
    /// (steering before queued). Pending input is durable, so a reload renders exactly what is
    /// still waiting — and each item carries the identity the edit/remove/steer endpoints take.
    #[serde(default)]
    pub inbox: Vec<QueuedMessage>,
    /// Whether a stop is holding that inbox: the pending messages are still there, but nothing will
    /// be claimed until the operator asks for work again.
    ///
    /// Durable, like the inbox itself, so a browser that reloads (or a harness that restarts) shows
    /// a stopped queue as stopped instead of looking like it is about to run.
    #[serde(default)]
    pub inbox_held: bool,
    /// The context window size in tokens — the denominator for the status bar.
    #[serde(default)]
    pub context_length: u64,
    /// The tokens the current prompt-side context occupies (system prompt + tool
    /// schemas + transcript) — the status bar's numerator. Unlike the cumulative
    /// `usage`, this is a *window* quantity: it is what the next request will send,
    /// so it belongs beside `context_length` (and never exceeds it while under
    /// pressure). `#[serde(default)]` keeps older backends working.
    #[serde(default)]
    pub pressure_tokens: u64,
    /// Whether the model may ask the user a question in this session. The user's
    /// composer toggle switches it off when they step away; the tool then fails with
    /// `QUESTIONS_DISABLED` instead of blocking on an absent user. `serde(default)`
    /// keeps sessions persisted before the feature working (they default to enabled).
    #[serde(default = "questions_enabled_default")]
    pub questions_enabled: bool,
    /// The question this session's suspended turn is waiting on, if any. The
    /// websocket `init` snapshot carries it, so a browser that reconnects or reloads
    /// re-renders the pending question and can still answer it (spec §5.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_question: Option<PendingQuestionView>,
    /// This session's background jobs (`bash(run_in_background: true)`), with their
    /// statuses and recent output. Metadata, never a conversation row: the UI renders
    /// them as a background-tasks panel. `serde(default)` keeps older backends working.
    #[serde(default)]
    pub jobs: Vec<JobView>,
    /// The tool calls the model is still writing, with the argument characters streamed so
    /// far (see [`ComposingCall`]). Ephemeral: never a conversation row, and each entry
    /// clears when its result arrives. The websocket `init` snapshot carries it so a
    /// reconnecting browser sees the composition in progress rather than an empty view.
    #[serde(default)]
    pub composing: Vec<ComposingCall>,
    /// How fast the model is writing (the status bar's `tok/s`), when a measurement exists.
    /// Ephemeral like the rest of the live state: the snapshot carries it so a reconnect
    /// mid-stream shows the rate immediately, and it is kept after the turn so an idle status
    /// bar can still say how fast the last reply was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_rate: Option<StreamRateView>,
    /// The context-compaction pass in flight (or the checkpoint it just wrote), so a browser
    /// can watch the harness compress its own context. Ephemeral like [`Session::composing`]:
    /// the `init` snapshot carries it, so reconnecting mid-compaction is not blind, and it
    /// clears when the turn ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionView>,
    /// The provider request the harness is **waiting to retry**, so a browser that connects during the
    /// wait sees the same line the live stream carries (see [`SessionEvent::ProviderRetry`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryView>,
}

/// A provider request the harness could not reach, and the wait before it tries again
/// (`SessionEvent::ProviderRetry`, and `harness_client::retry` for the schedule).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RetryView {
    /// Which attempt just failed (1 is the first).
    #[serde(default)]
    pub attempt: u32,
    /// How long the harness waits before the next one.
    #[serde(default)]
    pub delay_ms: u64,
    /// The transport's own words (`http error: error sending request for url (…)`).
    #[serde(default)]
    pub error: String,
}

/// A context-compaction pass, as the browser watches it.
///
/// Compaction spends a *model call* to rewrite the conversation head, which for a large
/// context is tens of seconds of generation. Without this the operator saw nothing at all —
/// the transcript simply stopped growing and the context meter dropped — so the harness
/// publishes the checkpoint as it is written.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CompactionView {
    /// Whether a pass is running **right now**. `false` with text present means the pass
    /// finished and the checkpoint is still on screen for the rest of the turn.
    #[serde(default)]
    pub active: bool,
    /// The checkpoint characters streamed so far, verbatim — possibly an incomplete sentence
    /// while the model is still writing, which is the point: it is the token stream.
    #[serde(default)]
    pub text: String,
    /// The **reasoning** characters streamed so far, when the model reports its thinking
    /// separately from the checkpoint. A reasoning model can spend thousands of tokens deciding
    /// what to keep before writing a word of the checkpoint; without this the live view would
    /// look stalled for exactly the phase that takes longest.
    #[serde(default)]
    pub thinking: String,
}

/// The default of [`Session::questions_enabled`]: asking is on unless the user
/// deliberately switched it off.
pub(crate) fn questions_enabled_default() -> bool {
    true
}

/// A pending user question as the browser sees it: the correlation id plus the
/// (already validated) questions. It is the payload of
/// [`SessionEvent::UserQuestion`] and the `pending_question` field of the session
/// snapshot, so a live event and a reconnect see the same shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingQuestionView {
    /// The harness-assigned id of this pending question.
    pub question_id: String,
    /// The questions to render, in order.
    pub questions: Vec<UserQuestion>,
}

impl Session {
    /// A fresh session (empty conversation) with the given identity.
    ///
    /// This is a *view* DTO: the `messages` transcript is derived from the live
    /// session's [`SessionEngine`] (its snapshot), and the real state (the event
    /// log, meter, and subsystems) lives in that engine. `new` still exists for the
    /// API fallback and tests where no engine is driving.
    pub fn new(id: &str, workspace: &str, name: &str) -> Self {
        Session {
            retry: None,
            id: id.to_string(),
            workspace: workspace.to_string(),
            name: name.to_string(),
            model: None,
            provider: None,
            created: harness_database::today(),
            messages: Vec::new(),
            rows: Vec::new(),
            // Nothing is running in a session that was just created.
            sending: false,
            goals: Vec::new(),
            todos: Vec::new(),
            usage: None,
            inbox: Vec::new(),
            // A brand-new session has nothing pending, so there is nothing for a stop to hold.
            inbox_held: false,
            rows_base_seq: None,
            rows_has_more: false,
            message_count: 0,
            context_length: 0,
            pressure_tokens: 0,
            questions_enabled: true,
            pending_question: None,
            jobs: Vec::new(),
            // Nothing is being composed in a session that was just created.
            composing: Vec::new(),
            stream_rate: None,
            // Nothing is compacting in a session that was just created.
            compaction: None,
        }
    }
}

/// A serialized view of a tool call the agent requested, for the websocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallInfo {
    /// The index of the tool call within the assistant turn.
    pub index: usize,
    /// The tool-call id (links to the `tool`-role result message).
    pub call_id: String,
    /// The function/tool name.
    pub name: String,
    /// The (assembled) JSON arguments string.
    pub arguments: String,
}

impl From<&ToolCall> for ToolCallInfo {
    fn from(call: &ToolCall) -> Self {
        ToolCallInfo { index: 0, call_id: call.id.clone(), name: call.function.name.clone(), arguments: call.function.arguments.clone() }
    }
}

/// A tool call the model is **still writing**, as the browser sees it.
///
/// The payload of [`SessionEvent::ToolCall`] is one *delta* (a slice of the arguments, and
/// sometimes the id or name). The session accumulates those per index into this shape, so
/// the frontend can show the tokens arriving — a large `write`/`edit`/`bash` call is
/// generated token by token, and without this the operator sees nothing until it lands.
///
/// It is never a conversation row: the assembled call is what the transcript records. Each
/// entry disappears when its own `ToolResult` arrives, and the snapshot carries whatever is
/// still in flight, so a reload or a session switch mid-composition is not blind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComposingCall {
    /// The index of the tool call within the assistant turn (the deltas' grouping key).
    pub index: usize,
    /// The tool-call id, once a delta has carried it (bound authoritatively by `ToolCalls`).
    #[serde(default)]
    pub call_id: String,
    /// The function/tool name, once a delta has carried it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The argument characters streamed so far, verbatim and possibly incomplete JSON.
    #[serde(default)]
    pub arguments: String,
}

/// A single flattened, *visible* conversation row — the exact shape the
/// frontend renders.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageRow {
    /// A user message, with any images the user attached to it.
    User {
        id: String,
        text: String,
        /// Attached images, in the order the user attached them. Omitted from the wire when
        /// empty, which is the common case, so an image-less transcript is byte-identical to
        /// what it was before vision existed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    /// An engine-injected **workspace-instruction** frame (`AGENTS.md` and its
    /// siblings, plus the set/update/remove deltas). It is a durable user node on the
    /// log — the model reads it in the transcript — but the conversation surfaces it
    /// as its own row, so the user can see *when* the workspace rules entered the
    /// context and what they said.
    Instructions { id: String, text: String },
    /// The **system prompt** a turn's requests carry, folded when the envelope changes.
    /// The prompt itself is prepended to every request and never stored in the transcript;
    /// this row is how the browser can mention the injection (conversation) and audit the
    /// exact text (details).
    SystemPrompt { id: String, text: String },
    /// The agent's accumulated reasoning (folded from per-token `Thinking` deltas).
    Thinking { id: String, text: String },
    /// The agent's accumulated reply (folded from per-token `Content` deltas).
    Content { id: String, text: String },
    /// The fully assembled tool calls for one assistant turn (authoritative).
    ToolCalls { id: String, tool_calls: Vec<ToolCallInfo> },
    /// The result of executing a single tool call. `meta` is the tool's presentation metadata (the
    /// applied diff of an `edit`, say): the browser draws it, the model never reads it.
    ToolResult {
        id: String,
        call_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Value>,
    },
    /// A turn the user stopped before the agent finished.
    Stopped { id: String, text: String },
    /// An error that occurred while processing the turn.
    Error { id: String, text: String },
}

/// One visible row **with the log sequence it belongs to**.
///
/// The sequence is the **paging cursor**: a window is the rows from `base_seq` on, and an older page
/// is the rows of the log range before it. The row's own fields are flattened, so the browser sees
/// exactly the shape it always did, with `seq` alongside (which is also a stable key).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowView {
    /// The sequence number of the log event this row came from (see [`MessageRow`]).
    pub seq: SeqNo,
    /// The row itself.
    #[serde(flatten)]
    pub row: MessageRow,
}

impl RowView {
    /// One row at `seq`.
    pub fn at(seq: SeqNo, row: MessageRow) -> Self {
        RowView { seq, row }
    }
}

/// One **older page** of a conversation: the rows (and the transcript slice) of the log just before
/// a window's cursor, re-derived from the log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page {
    /// The page's rows, oldest first.
    pub rows: Vec<RowView>,
    /// The transcript slice that goes with them.
    #[serde(default)]
    pub messages: Vec<Message>,
    /// The sequence of the first row: the cursor for the *next* older page.
    pub base_seq: SeqNo,
    /// Whether the log holds anything older than this page.
    pub has_more: bool,
    /// How many **messages** the whole conversation holds (unchanged by paging; the browser
    /// recomputes what it is still missing from this and the rows it now has).
    #[serde(default)]
    pub message_count: usize,
}

/// Monotonic id source for [`MessageRow`]s, so the frontend gets stable keys
/// across reloads (a reload re-renders the *same* rows the server already holds).
pub(crate) static ROW_ID_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_row_id() -> String {
    format!("row-{}", ROW_ID_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// A live update pushed over the websocket while the agent is working.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum SessionEvent {
    /// A user message was accepted and handed to the orchestrator.
    UserMessage {
        /// The message text.
        text: String,
        /// Images attached to it, in order (see [`MessageRow::User`]).
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
    /// A workspace-instruction frame was injected into the context (the baseline, or
    /// a set/update/remove delta). Metadata-with-a-row: it folds a visible
    /// `Instructions` row and is never a plain user bubble.
    Instructions { text: String },
    /// The system prompt a turn's requests carry, (re)injected because the envelope
    /// changed — the first turn of a session, or an edit from the settings modal.
    ///
    /// It is metadata-with-a-row, like `Instructions`: the prompt is prepended to every
    /// request and never stored in the transcript, so a `SystemPrompt` row is what lets the
    /// conversation *mention* the injection and the details view audit the exact text.
    SystemPrompt { text: String },
    /// A piece of the agent's thinking/reasoning.
    Thinking { text: String },
    /// A piece of the agent's normal reply.
    Content { text: String },
    /// A partial tool-call fragment while the agent is still composing it.
    ToolCall { index: usize, call_id: String, name: Option<String>, arguments: String },
    /// The fully assembled tool calls for one assistant turn (authoritative).
    ToolCalls { calls: Vec<ToolCallInfo> },
    /// The result of executing a single tool call, with the tool's presentation metadata (the
    /// applied diff of an `edit`, say) alongside the text the model reads.
    ToolResult {
        call_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Value>,
    },
    /// The turn finished (final assistant content has been sent).
    TurnComplete,
    /// The user stopped the turn before the agent finished.
    Stopped,
    /// Something went wrong while processing the turn.
    Error { message: String },
    /// A provider request failed **before it was answered** — the connection, or a status that means
    /// "try again shortly" — and the harness is waiting to retry it (`harness_client::retry`).
    ///
    /// Metadata, never a row: a turn that is going to be retried has not failed, and an error bubble per
    /// attempt would fill the conversation with the same sentence N times. The composing view shows it
    /// while it lasts, so a turn waiting on a provider that is down is visibly *retrying* rather than
    /// frozen — which is exactly the state the operator could not tell from a hang.
    ProviderRetry {
        /// Which attempt just failed (1 is the first).
        attempt: u32,
        /// How long the harness waits before the next one.
        delay_ms: u64,
        /// The provider's own words, as the transport reported them (`http error: …`).
        error: String,
        /// Whether the attempt being retried had already **streamed part of an answer** before the
        /// body stopped. Those rows are not this turn's reply, so the session and the browser drop
        /// them: the retried answer is the only one on screen. A connect failure that produced
        /// nothing sets this false, and nothing is dropped.
        #[serde(default)]
        discard_partial: bool,
    },
    /// A turn began (broadcast from [`SessionEngine::append_turn_start`]).
    TurnStart,
    /// A step of a turn began (broadcast from [`SessionEngine::append_step_start`]).
    StepStart,
    /// A turn ended with the given label (`finished`, `stopped`, `blocked`, `max-tokens`).
    TurnEnd { reason: String },
    /// The context pressure changed (any surface/token change). Signals the
    /// frontend to update its "context full" meter.
    ContextPressure {
        /// `current_tokens / context_window` (>= 1.0 means over budget).
        pressure_ratio: f64,
        /// Projected free space in the window.
        projected_tokens: u64,
        /// The current prompt-side token price.
        current_tokens: u64,
        /// The context window this pressure is measured against.
        context_window: u64,
    },
    /// The cumulative token usage (and the context window it is measured against)
    /// moved. Metadata, never a row: the status bar's numerator/denominator update
    /// live as each response commits its usage, and whenever the window changes.
    /// How fast the model is producing tokens (the status bar's `tok/s`). Metadata, never a
    /// row: a display metric, emitted while the stream moves (throttled — see
    /// `harness_metering::Throughput`) and once more when the request finishes with the
    /// provider's own count.
    StreamRate {
        /// Tokens per second over the measured window.
        tokens_per_second: f64,
        /// Tokens in this reply.
        tokens: u64,
        /// Whether the number is the provider's own rather than a stream estimate.
        exact: bool,
    },
    Usage {
        /// Cumulative usage for the whole session (the numerator).
        usage: SessionUsage,
        /// The context window in tokens (the denominator).
        context_length: u64,
    },
    /// Compaction started: a lock is held until the matching `CompactionEnd`.
    CompactionStart,
    /// A piece of the checkpoint the summarizer is writing **right now**.
    ///
    /// Stage 2 is a model call, and for a large context it takes tens of seconds during which
    /// the operator otherwise sees nothing move. This carries the incremental text so the
    /// Composing tab can show the model compacting the context live, exactly as it shows a
    /// tool call being written. Never a row: the committed checkpoint arrives as
    /// [`SessionEvent::CompactionSummary`], and the fragments must not be replayed into the
    /// transcript.
    CompactionProgress {
        /// The incremental checkpoint text (a fragment, not the whole checkpoint).
        text: String,
    },
    /// A piece of the summarizer's **reasoning** about the checkpoint.
    ///
    /// Kept apart from [`SessionEvent::CompactionProgress`] because it is not the checkpoint:
    /// a reasoning model deliberates over what to keep before writing anything, and that phase
    /// is the one that most looks like a stall. Never a row, like the rest of the compaction
    /// lifecycle.
    CompactionThinking {
        /// The incremental reasoning text (a fragment).
        text: String,
    },
    /// A Stage-1 tool-result was pruned (truncated).
    CompactionPrune {
        /// The heuristic token cost of the shadowed node (Shadow-Price).
        shadowed_price: u64,
        /// The pruned tool results.
        pruned: Vec<PrunedToolInfo>,
    },
    /// A Stage-2 range was summarized and committed, rendering as a
    /// `<compacted-summary>` node.
    CompactionSummary {
        /// The inclusive `[start, end]` surface-range the summary shadows.
        range: (u64, u64),
        /// The consolidated checkpoint text.
        text: String,
        /// The provider that generated the summary.
        provider: String,
        /// The model that generated the summary.
        model: String,
        /// The generation token budget used.
        max_tokens: u64,
        /// The heuristic token cost of the shadowed range (Shadow-Price).
        shadowed_price: u64,
    },
    /// Compaction finished, releasing the lock (`error` set means it failed).
    CompactionEnd { error: Option<String> },
    /// A goal snapshot write (create/edit/pause/resume/complete/block/clear). This is
    /// metadata — surfaced separately in the UI, never a conversation bubble.
    GoalChange { change: GoalChangePayload },
    /// A goal continuation prompt queued by the round driver. It is a conversation
    /// node (already folded into a row when emitted) resolving to a `user` message
    /// carrying goal attribution.
    AttributedGoalMessage { msg: AttributedGoalMessage },
    /// The agent's task list changed (`todo_write`). Metadata, never a row: the session
    /// projects it separately, and every write replaces the whole list. An empty list is
    /// broadcast when a new turn starts after the previous one finished cleanly, so the
    /// UI retires a finished checklist; an interrupted turn's list survives into its
    /// continuation and no clear is broadcast.
    Todos { todos: Vec<TodoItem> },
    /// The turn is suspended on a question for the user (`ask_user_question`). The
    /// browser swaps its composer for the question card; a browser that connects
    /// later gets the same payload from the session snapshot's `pending_question`.
    UserQuestion { question_id: String, questions: Vec<UserQuestion> },
    /// The pending question was answered, aborted, or dismissed, so the composer goes
    /// back to its normal input.
    UserQuestionResolved { question_id: String },
    /// The user switched the "may the model ask questions?" toggle. Metadata: the
    /// composer button reflects it, and a second tab stays in sync.
    UserQuestionsEnabled { enabled: bool },
    /// A background job was started or settled. Metadata, never a row: the UI upserts it
    /// into the session's background-tasks panel by id.
    JobChange { job: JobView },
    /// The agent's pending inbox changed (a message was queued, steered, edited, removed, claimed,
    /// or cleared, or a stop held/released it). Metadata, never a row: the browser mirrors the
    /// pending list from this, and a claimed message arrives separately as an ordinary
    /// `UserMessage` row when it enters the transcript.
    Inbox {
        messages: Vec<QueuedMessage>,
        /// Whether a stop is holding the list: the messages are still pending, and nothing will be
        /// claimed until the operator asks for work again.
        held: bool,
    },
}
