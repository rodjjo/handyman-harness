//! # harness-surface
//!
//! The event-sourced heart of the agent runtime: an append-only, immutable
//! **event log** coupled with an ordered **Surface** — the active view of which
//! log entries are currently visible to the model and the caller.
//!
//! ## Design
//!
//! Conversations are *never* stored as a mutable list of messages. Instead every
//! action (a turn/step boundary, a message, a compaction step, a request
//! envelope) is **appended** to the log with a monotonically increasing 64-bit
//! sequence number ([`Event`]). The [`Surface`] is an ordered list of those
//! sequence numbers, identifying the subset that is visible right now.
//!
//! Two operations mutate the surface, both **deterministic** on the event list:
//!
//! - **append** — a normal message (user / assistant / tool result) has its
//!   sequence number pushed to the end of the surface.
//! - **replace (shadowing)** — used by compaction/pruning. An inclusive range of
//!   sequence numbers currently on the surface is dropped and replaced, in place,
//!   by a single new sequence number. The raw events stay in the log (for audit
//!   and replay) but are *shadowed* — hidden from future model invocations.
//!
//! Replaying every event from index 0 deterministically rebuilds the exact
//! same surface — this is [Invariant #1](crate#invariants).
//!
//! ## What this crate does *not* do
//!
//! It owns **no** token pricing. Pricing a node is independent of how it landed
//! on the surface, so it lives in `harness-metering` (which depends only on
//! `harness-client`). The Shadow-Price Protocol keeps folds O(1) by having the
//! metering events declare the [`Event::CompactionPrune::shadowed_price`]; the
//! fold itself lives in `harness-metering`, so this crate never calls metering.
//!
//! ## Invariants
//!
//! 1. **Replay determinism** — `EventLog::replay` reconstructs the identical
//!    surface from any event slice.
//! 2. **Tool-pairing integrity** — replace boundaries never split an assistant
//!    tool call from its matching tool result (enforced by callers; see
//!    `harness-compaction`).

use std::collections::HashMap;

use harness_client::api::{Message, ToolCall, Usage};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Re-exported so a caller that mints an id for a surface type (a compaction pass, a pending inbox
/// message) uses the same uuid the events carry.
pub use uuid::Uuid as SurfaceUuid;

/// A monotonically increasing, 64-bit unsigned sequence number.
pub type SeqNo = u64;

/// Why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    /// The turn produced a final reply and finished normally.
    Completed,
    /// The turn was aborted (e.g. stopped by the user).
    Aborted,
    /// The turn is blocked (e.g. an unrecoverable error).
    Blocked,
    /// The turn ended because it hit the model's max-tokens limit.
    MaxTokens,
}

/// The metadata of a Stage-2 compaction summary: the range it shadows and the
/// consolidated checkpoint text it carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryMeta {
    /// The inclusive `[start, end]` surface-range this summary shadows.
    pub range: (SeqNo, SeqNo),
    /// The consolidated checkpoint text, rendered wrapped in
    /// `<compacted-summary>` tags when the node resolves.
    pub text: String,
    /// The provider that generated the summary.
    pub provider: String,
    /// The model that generated the summary.
    pub model: String,
    /// The generation token budget used for the summarization call.
    pub max_tokens: u64,
}

/// One pruned (truncated) tool result carried by a [`Event::CompactionPrune`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunedTool {
    /// The tool-call id this truncated result is the result of.
    pub tool_call_id: String,
    /// The truncated tool-result content (first/last 1000 code points + marker).
    pub content: String,
}

// --- Goal domain events ------------------------------------------------------
//
// Goal lifecycle events live here (inside `Event`) so they ride the same
// append-only log as the rest of the conversation and replay deterministically.
// The *state machine* over these events (GoalState / transitions / CAS) lives in
// `harness-goals`, which depends on this crate for the event-primitive types —
// keeping `harness-goals -> harness-surface` acyclic. Only the *persistent* part
// of a goal (its `GoalPhase`) is persisted; the runtime `GoalActivation` (whether
// the current process is *permitted* to keep driving) stays in-memory in
// `harness-goals` and is never serialized.

/// A goal identifier: a UUID string.
pub type GoalId = String;

// --- Todo lists (`todo_write`) ----------------------------------------------
//
// The agent's task list is a *whole-list snapshot* recorded as one `todo/write` event,
// so a replay simply adopts the latest one seen. The payload types live here (with the
// other log payloads) while the tool, its schema and its validation live in
// `harness-todo-tools`, which depends on this crate — keeping the dependency acyclic,
// exactly like `harness-goals`.

/// The three-state status of one todo item. Persisted in the event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// Not started.
    Pending,
    /// Being worked on right now.
    InProgress,
    /// Finished.
    Completed,
}

impl TodoStatus {
    /// The wire/JSON spelling (`pending` / `in_progress` / `completed`).
    pub fn as_str(&self) -> &'static str {
        match self {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Completed => "completed",
        }
    }
}

/// One task in the agent's list: a short imperative line plus its status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// What the task is — a trimmed, non-empty imperative line.
    pub content: String,
    /// Where it stands.
    pub status: TodoStatus,
}

/// The status counts a `todo_write` result reports (and the UI shows).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoCounts {
    /// Tasks not started.
    pub pending: usize,
    /// Tasks being worked on (camelCase on the wire, matching the spec).
    #[serde(rename = "inProgress")]
    pub in_progress: usize,
    /// Finished tasks.
    pub completed: usize,
}

impl TodoCounts {
    /// Count a list by status.
    pub fn of(todos: &[TodoItem]) -> Self {
        let mut counts = TodoCounts::default();
        for todo in todos {
            match todo.status {
                TodoStatus::Pending => counts.pending += 1,
                TodoStatus::InProgress => counts.in_progress += 1,
                TodoStatus::Completed => counts.completed += 1,
            }
        }
        counts
    }
}

/// The durable lifecycle phase of a goal. Persisted in the event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPhase {
    /// The goal is ongoing and eligible for autonomous execution.
    Active,
    /// The goal was paused (by the caller or the model); not driven.
    Paused,
    /// The goal cannot proceed without human clarification or intervention.
    Blocked,
    /// The goal objective has been verifiably finished.
    Complete,
}

/// The verb recorded on a [`Event::GoalChange`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalChangeOperation {
    /// A goal was created.
    Create,
    /// The objective was edited.
    Edit,
    /// The goal was paused.
    Pause,
    /// The goal was resumed.
    Resume,
    /// The goal was completed.
    Complete,
    /// The goal was blocked.
    Block,
    /// The goal was soft-deleted (the id is recorded as seen to forbid reuse).
    Clear,
}

/// Who created a goal. Persisted in the log, and the basis of the agent's authority
/// over it: an agent may pause/resume (and otherwise manage) only a goal it created,
/// may only *complete* a user-created one, and may not create a goal while a user goal
/// is active. The **user** may manage any goal, whichever side created it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalOrigin {
    /// The user added the goal (the REST surface). It starts Paused.
    User,
    /// The agent added the goal (the `create_goal` tool). It starts Active.
    Agent,
}

impl Default for GoalOrigin {
    /// A log written before this field existed cannot say who created a goal; treating
    /// it as user-created is the conservative default — the agent gets the narrower
    /// authority and the user's goals keep priority.
    fn default() -> Self {
        GoalOrigin::User
    }
}

/// A complete goal snapshot carried by a [`Event::GoalChange`]. Self-contained and
/// `Send`-free of `harness-goals` so the event can live in `harness-surface`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalChangePayload {
    /// The goal identifier.
    pub goal_id: GoalId,
    /// The revision bumped on every successful mutation.
    pub revision: u32,
    /// The natural-language objective.
    pub objective: String,
    /// The durable lifecycle phase.
    pub phase: GoalPhase,
    /// Who created the goal (the agent's authority basis).
    #[serde(default)]
    pub origin: GoalOrigin,
    /// The blocker `(code, message)`, when `phase == Blocked`.
    pub blocker: Option<(String, String)>,
    /// The maximum number of autonomous rounds allowed (`0` = unlimited).
    pub max_goal_rounds: u64,
    /// Rounds already started for this goal.
    pub rounds_started: u64,
    /// The Unix-epoch-millis timestamp of the last write.
    pub updated: i64,
}

/// A goal continuation prompt queued by the round driver. The driver constructs it
/// (carrying the goal it is driving, the current revision/round/turn/step and the
/// prompt text), the log assigns its sequence number on append, and `resolve()` folds
/// it into an attributed `user` row so the model sees which goal's instruction it is
/// acting on. It is a conversation node; the matching [`Event::AttributedGoalMessage`]
/// variant wraps it with the assigned sequence number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributedGoalMessage {
    /// The goal this continuation belongs to.
    pub goal_id: GoalId,
    /// The goal revision the instruction acts on (CAS ground truth).
    pub revision: u32,
    /// The round the driver was on when it queued this prompt.
    pub round: u64,
    /// The continuation prompt text.
    pub text: String,
    /// The turn the prompt was queued in (for attribution / audit).
    pub turn: u64,
    /// The step the prompt was queued in (for attribution / audit).
    pub step: u64,
}

/// One image attached to a user message.
///
/// A *reference*, not the bytes: the resized image lives on disk under the session's attachment
/// directory. The log needs the path (the request builder reads it to build the OpenAI `image_url`
/// part) and the browser needs the bare file name (it fetches `/api/attachments/<session>/<name>`),
/// so both ride along; the dimensions and byte size are carried too, because both the token meter
/// and the UI want them and neither should have to decode the image again to learn them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// Absolute path of the stored file on this machine.
    pub path: String,
    /// The file's name inside the session's attachment directory (what the browser fetches).
    pub name: String,
    /// The media type of the stored bytes (`image/jpeg`, `image/png`, …).
    pub media_type: String,
    /// Width in pixels, after any resize.
    pub width: u32,
    /// Height in pixels, after any resize.
    pub height: u32,
    /// The size of the stored file, in bytes.
    pub bytes: u64,
}

impl ImageAttachment {
    /// The attachment for a stored file, deriving the browser-facing name from the path.
    pub fn new(path: impl Into<String>, media_type: impl Into<String>, width: u32, height: u32, bytes: u64) -> Self {
        let path = path.into();
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        ImageAttachment { path, name, media_type: media_type.into(), width, height, bytes }
    }
}

/// Which of an agent's two pending-input lists an inbox mutation targets.
///
/// The split is the whole scheduling contract: **`NextStep`** input is admitted at the next
/// *step* boundary of the running turn (the operator "steers" the current work — no interrupt,
/// the message rides the very next model request), while **`NextTurn`** input waits for the
/// current turn to finish and opens the next one (the queue). `NextStep` is always delivered
/// before `NextTurn`, because a steer must never be overtaken by a queued turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxTarget {
    /// Prompt(s) awaiting their own turn, after the current one closes.
    NextTurn,
    /// Input awaiting the next step boundary of the running turn.
    NextStep,
}

/// What supplied one pending inbox message, so the UI can tell operator input from engine context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingSource {
    /// The operator typed it (the queue's "steering" or "queued" rows).
    User,
    /// The engine or a tool supplied it as context (a settled job's notice, tool-result
    /// continuation context). It is admitted the same way but never shown as the operator's.
    Context,
}

/// One message waiting in an agent's inbox.
///
/// It is deliberately *not* a transcript message: a pending message is not part of the conversation
/// the model sees until it is claimed at a boundary and appended as an ordinary user node. That is
/// what makes it editable and removable — and what keeps a steer from rewriting the request that is
/// already in flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMessage {
    /// Stable identity, used to edit, remove, or claim exactly this message.
    pub id: String,
    /// The message text.
    pub text: String,
    /// Images attached to it (already prepared and stored).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    /// Where the message came from.
    pub source: PendingSource,
}

/// One normalized inbox mutation, ready to be recorded as [`Event::InboxSpliced`].
///
/// The fields mirror `Array.prototype.splice`: `start` and `removed` are resolved against the list
/// as it stood, and `inserted` is what takes their place. `outcome` marks a mutation that
/// *discarded* messages (an explicit cancel) rather than consuming them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxSplice {
    /// The list that changed.
    pub target: InboxTarget,
    /// Position the splice starts at.
    pub start: usize,
    /// How many messages were removed there.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub removed: usize,
    /// Messages inserted at `start`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inserted: Vec<PendingMessage>,
    /// Set when the removed messages were dropped rather than delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canceled: Option<bool>,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// The two ordered pending-message lists, folded from the log's inbox splices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxState {
    /// Prompts awaiting individual turns.
    pub next_turn: Vec<PendingMessage>,
    /// Input awaiting the next step boundary.
    pub next_step: Vec<PendingMessage>,
    /// Whether a stop is holding the inbox: pending messages stay pending, but nothing is claimed
    /// until the operator asks for work again.
    ///
    /// It is part of the fold (and therefore durable) rather than engine state, because "stop means
    /// stopped" has to survive a restart: a queue the operator stopped must not quietly run when the
    /// harness comes back up.
    pub held: bool,
}

impl InboxState {
    /// Whether either list holds work.
    pub fn has_pending(&self) -> bool {
        !self.next_turn.is_empty() || !self.next_step.is_empty()
    }

    /// The list a target names.
    pub fn list(&self, target: InboxTarget) -> &[PendingMessage] {
        match target {
            InboxTarget::NextTurn => &self.next_turn,
            InboxTarget::NextStep => &self.next_step,
        }
    }

    /// Where one pending identity sits, across both lists.
    pub fn locate(&self, id: &str) -> Option<(InboxTarget, usize)> {
        if let Some(index) = self.next_turn.iter().position(|message| message.id == id) {
            return Some((InboxTarget::NextTurn, index));
        }
        self.next_step.iter().position(|message| message.id == id).map(|index| (InboxTarget::NextStep, index))
    }

    /// Resolve a splice request against this state, normalizing `start`/`delete_count` the way
    /// `Array.prototype.splice` does (negative offsets count from the end; both are clamped).
    ///
    /// `canceled` marks the removed messages as discarded rather than delivered. The returned
    /// splice is what must be recorded, so a replay applies exactly the same change.
    pub fn splice(&self, target: InboxTarget, start: isize, delete_count: usize, inserted: Vec<PendingMessage>, canceled: bool) -> InboxSplice {
        let list = self.list(target);
        let actual_start = if start < 0 {
            (list.len() as isize + start).max(0) as usize
        } else {
            (start as usize).min(list.len())
        };
        let actual_removed = delete_count.min(list.len() - actual_start);
        InboxSplice {
            target,
            start: actual_start,
            removed: actual_removed,
            inserted,
            canceled: canceled.then_some(true),
        }
    }

    /// Apply one recorded splice, rejecting a message id that is already pending in either list.
    ///
    /// An invalid splice (one a caller could only produce by tampering) is skipped rather than
    /// panicking on read: the log stays readable and the offending mutation has no effect.
    pub fn apply(&mut self, splice: &InboxSplice) {
        let list_len = self.list(splice.target).len();
        if splice.start > list_len || splice.start + splice.removed > list_len {
            return;
        }
        // Remove first: a replacement carrying the same identity (an edit) must not be mistaken for
        // a duplicate of the message it replaces.
        {
            let list = match splice.target {
                InboxTarget::NextTurn => &mut self.next_turn,
                InboxTarget::NextStep => &mut self.next_step,
            };
            list.drain(splice.start..splice.start + splice.removed);
        }
        // Then accept the insertions under an immutable borrow: an id already pending in either list
        // (or twice in this splice) is dropped, so "one identity, one pending slot" holds however a
        // log was written.
        let mut accepted: Vec<PendingMessage> = Vec::new();
        for message in &splice.inserted {
            if self.locate(&message.id).is_some() || accepted.iter().any(|pending| pending.id == message.id) {
                continue;
            }
            accepted.push(message.clone());
        }
        let list = match splice.target {
            InboxTarget::NextTurn => &mut self.next_turn,
            InboxTarget::NextStep => &mut self.next_step,
        };
        for (offset, message) in accepted.into_iter().enumerate() {
            list.insert(splice.start + offset, message);
        }
    }

    /// Claim one step's batch: **all** of `next_step`, and — only for a turn boundary — exactly
    /// one item from `next_turn`.
    ///
    /// Queued prompts are delivered one per turn; steering is delivered as a batch at the next
    /// step. Returns the two splices to record (draining them) so the caller can remove them from
    /// the durable inbox and append the claimed messages to the transcript.
    ///
    /// A **held** inbox claims nothing at all: the operator stopped this session, so neither a
    /// queued prompt nor a steer starts work until the hold is released. Returning an empty plan
    /// (rather than asserting) is what lets a wake that raced the stop arrive harmlessly.
    pub fn claim_splices(&self, target: InboxTarget) -> Vec<InboxSplice> {
        if self.held {
            return Vec::new();
        }
        let mut splices = Vec::new();
        if !self.next_step.is_empty() {
            splices.push(self.splice(InboxTarget::NextStep, 0, self.next_step.len(), Vec::new(), false));
        }
        if target == InboxTarget::NextTurn && !self.next_turn.is_empty() {
            splices.push(self.splice(InboxTarget::NextTurn, 0, 1, Vec::new(), false));
        }
        splices
    }
}

/// One event in the append-only log.
///
/// Events split into two families:
///
/// - **conversation nodes** (`UserMessage`, `AssistantMessage`, `ToolResult`,
///   and the two compaction nodes) which appear on the [`Surface`];
/// - **metadata** (boundaries, compaction lifecycle, request envelopes, inbox splices) which
///   live in the log for audit and replay but are not visible messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// --- Boundaries ---
    /// A turn began.
    TurnStart { seq: SeqNo, turn: u64 },
    /// A turn ended.
    TurnEnd { seq: SeqNo, turn: u64, reason: TurnEndReason },
    /// A step of a turn began.
    StepStart { seq: SeqNo, turn: u64, step: u64 },

    /// --- Conversation messages (surface nodes) ---
    /// A user message, optionally carrying images the user attached.
    ///
    /// The images are **references**, never bytes: the file lives in the session's attachment
    /// directory (see `harness-database`) and the log keeps only what is needed to find it and to
    /// describe it. That is what keeps a session file small enough to persist and replay.
    UserMessage {
        seq: SeqNo,
        text: String,
        /// Attached images, in the order the user attached them. Empty for the vast majority of
        /// messages (and for `serde`, missing means empty — sessions written before vision
        /// existed replay unchanged).
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
    /// An assistant message (content and/or requested tool calls).
    AssistantMessage { seq: SeqNo, content: Option<String>, tool_calls: Option<Vec<ToolCall>> },
    /// The agent's reasoning for one contiguous phase (log metadata, **not** a node).
    ///
    /// Thinking is never sent to the model — it is not part of the OpenAI transcript —
    /// but it *is* part of the conversation the user watches, so it is persisted here
    /// and re-interleaved into the visible rows when a session is restored. One event
    /// per contiguous thinking phase (deltas are coalesced), not one per token.
    AssistantThinking { seq: SeqNo, text: String },
    /// A tool execution result.
    ///
    /// `meta` is **presentation metadata** the tool recorded for this call — the applied diff hunks
    /// of a `write`/`edit`, say. It is persisted with the event so a restored session draws the same
    /// card, and it is never part of the tool message the model reads (that is `content`).
    ToolResult {
        seq: SeqNo,
        tool_call_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Value>,
    },

    /// --- Compaction lifecycle (surface nodes for the pruned/summary result) ---
    /// A compaction began (a lock is held until the matching `CompactionEnd`).
    CompactionStart { seq: SeqNo, id: Uuid, turn: u64 },
    /// A Stage-2 range was summarized. The event's own sequence number becomes
    /// the single `<compacted-summary>` node that shadows `summary.range`.
    CompactionSummary {
        seq: SeqNo,
        id: Uuid,
        summary: SummaryMeta,
        /// The exact heuristic token cost of the shadowed range (Shadow-Price).
        shadowed_price: u64,
        /// Provider usage of the summarization call, if any.
        usage: Option<Usage>,
    },
    /// A Stage-1 oversized tool result was pruned. The event's own sequence
    /// number becomes the truncated tool-result node that shadows
    /// `shadowed_seq`.
    CompactionPrune {
        seq: SeqNo,
        id: Uuid,
        pruned: Vec<PrunedTool>,
        /// The single tool-result sequence number being shadowed.
        shadowed_seq: SeqNo,
        /// The exact heuristic token cost of the shadowed node (Shadow-Price).
        shadowed_price: u64,
    },
    /// A compaction finished, releasing the lock (with an optional error).
    CompactionEnd { seq: SeqNo, id: Uuid, turn: u64, error: Option<String> },

    /// --- Request envelopes (log only) ---
    /// The canonical system prompt + tool schemas sent with a request.
    RequestHeader { seq: SeqNo, system_prompt: String, tool_schemas: String },
    /// The model context-window capacity.
    RequestContext { seq: SeqNo, context_window: u64 },
    /// The exact provider token usage of one committed LLM response (log only).
    ///
    /// Recorded once per response so the cumulative Token Usage Projection is
    /// rebuilt on reload and matches the pre-restart snapshot (Invariant #1:
    /// persist → reload → token metrics match). Like `RequestContext` it is
    /// metadata — never a conversation node and never sent to the model.
    UsageCommit { seq: SeqNo, usage: Usage },

    /// --- Goals ---
    /// A complete goal snapshot write (create/edit/pause/resume/complete/block/clear).
    ///
    /// This is **metadata** (like `TurnEnd`): it is NOT a conversation node, so it is
    /// never added to the surface and never resolved to a message the model sees. The
    /// UI surfaces it separately as session metadata (see `harness-httpd`).
    GoalChange { seq: SeqNo, change: GoalChangePayload },
    /// A goal continuation prompt queued by the round driver. This **is** a
    /// conversation node: it resolves to a `user` message carrying attribution
    /// (`name = "goal:{goal_id}@{revision}"`) so the model knows which goal's
    /// instruction it is acting on.
    AttributedGoalMessage { seq: SeqNo, msg: AttributedGoalMessage },

    /// --- Todos ---
    /// The agent's **complete** task list, as submitted by one `todo_write` call.
    ///
    /// This is **metadata** (like `GoalChange`): it is never a conversation node, never
    /// added to the surface and never resolved into a message the model sees. Every
    /// write replaces the previous list (last-write-wins), so a replay adopts the latest
    /// one; the session projection clears it when the next turn starts.
    TodoWrite { seq: SeqNo, todos: Vec<TodoItem> },

    /// --- Pending agent input ---
    /// One normalized mutation of an agent's durable pending-message lists.
    ///
    /// The inbox is event-sourced like everything else: `next-step`/`next-turn` are a fold over
    /// these splices, so pending input survives a reload, an edit is an event rather than client
    /// state, and a steered message is never lost to a race with the turn closing.
    InboxSpliced {
        seq: SeqNo,
        /// The list this mutation targets.
        target: InboxTarget,
        /// Position the splice starts at.
        start: usize,
        /// How many messages were removed there.
        removed: usize,
        /// Messages inserted at `start`.
        inserted: Vec<PendingMessage>,
        /// `true` when the removed messages were discarded (an explicit cancel) rather than
        /// claimed for delivery.
        canceled: Option<bool>,
    },

    /// The inbox was **held** (`held: true`, a stop) or **released** (`held: false`, the operator
    /// asking for work again).
    ///
    /// Metadata like the splices: it never becomes a node. It exists so "the user stopped this
    /// session" covers the pending input too — a stopped queue waits, and it still waits after a
    /// restart, until the operator's next instruction (or an explicit steer) releases it.
    InboxHeld { seq: SeqNo, held: bool },
}

impl Event {
    /// The sequence number this event carries.
    pub fn seq(&self) -> SeqNo {
        match self {
            Event::TurnStart { seq, .. }
            | Event::TurnEnd { seq, .. }
            | Event::StepStart { seq, .. }
            | Event::UserMessage { seq, .. }
            | Event::AssistantMessage { seq, .. }
            | Event::AssistantThinking { seq, .. }
            | Event::ToolResult { seq, .. }
            | Event::CompactionStart { seq, .. }
            | Event::CompactionSummary { seq, .. }
            | Event::CompactionPrune { seq, .. }
            | Event::CompactionEnd { seq, .. }
            | Event::RequestHeader { seq, .. }
            | Event::RequestContext { seq, .. }
            | Event::UsageCommit { seq, .. }
            | Event::GoalChange { seq, .. }
            | Event::AttributedGoalMessage { seq, .. }
            | Event::TodoWrite { seq, .. }
            | Event::InboxSpliced { seq, .. }
            | Event::InboxHeld { seq, .. } => *seq,
        }
    }
    /// Reassign this event's sequence number, preserving all other fields.
    ///
    /// Used when re-sequencing a log onto a fresh namespace (e.g. forking a
    /// session): the shadowing references are remapped first, then each event is
    /// given its new position's sequence number.
    pub fn set_seq(&mut self, seq: SeqNo) {
        match self {
            Event::TurnStart { seq: s, .. }
            | Event::TurnEnd { seq: s, .. }
            | Event::StepStart { seq: s, .. }
            | Event::UserMessage { seq: s, .. }
            | Event::AssistantMessage { seq: s, .. }
            | Event::AssistantThinking { seq: s, .. }
            | Event::ToolResult { seq: s, .. }
            | Event::CompactionStart { seq: s, .. }
            | Event::CompactionSummary { seq: s, .. }
            | Event::CompactionPrune { seq: s, .. }
            | Event::CompactionEnd { seq: s, .. }
            | Event::RequestHeader { seq: s, .. }
            | Event::RequestContext { seq: s, .. }
            | Event::UsageCommit { seq: s, .. }
            | Event::GoalChange { seq: s, .. }
            | Event::AttributedGoalMessage { seq: s, .. }
            | Event::TodoWrite { seq: s, .. }
            | Event::InboxSpliced { seq: s, .. }
            | Event::InboxHeld { seq: s, .. } => *s = seq,
        }
    }

    /// Whether this event is a conversation node that appears on the surface.
    pub fn is_node(&self) -> bool {
        matches!(
            self,
            Event::UserMessage { .. }
                | Event::AssistantMessage { .. }
                | Event::ToolResult { .. }
                | Event::CompactionSummary { .. }
                | Event::CompactionPrune { .. }
                | Event::AttributedGoalMessage { .. }
        )
    }
}

/// An ordered list of the sequence numbers of the visible conversation nodes.
///
/// The surface is produced by [`EventLog::replay`] and read by
/// [`EventLog::surface`]. It only ever contains nodes of [`Event::is_node`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Surface(Vec<SeqNo>);

impl Surface {
    /// The visible node sequence numbers, in surface order.
    pub fn seqs(&self) -> &[SeqNo] {
        &self.0
    }

    /// The number of visible nodes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the surface is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Consume the surface, returning the ordered visible node sequence numbers.
    ///
    /// Used by [`EventLog::from_events`] when rebuilding a log from a stored event
    /// slice (the reverse of [`EventLog::events`]) so the reconstructed log replays
    /// the identical surface.
    pub fn into_inner(self) -> Vec<SeqNo> {
        self.0
    }
}

/// The append-only event log plus the live projection of its surface.
///
/// Events are appended through the typed helpers (which assign sequence
/// numbers and maintain the surface); the same append semantics are reproduced
/// by [`EventLog::replay`] so a logged slice reconstructs the identical surface.
#[derive(Debug, Clone)]
pub struct EventLog {
    events: Vec<Event>,
    /// Monotonic counter for the next sequence number.
    next_seq: SeqNo,
    /// Position of each sequence number in `events` (for O(1) resolution).
    seq_index: HashMap<SeqNo, usize>,
    /// The ordered visible node sequence numbers.
    surface: Vec<SeqNo>,
    /// Whether a [`Event::CompactionStart`] is still open (a compaction lock).
    locked: bool,
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLog {
    /// An empty log.
    pub fn new() -> Self {
        EventLog { events: Vec::new(), next_seq: 0, seq_index: HashMap::new(), surface: Vec::new(), locked: false }
    }

    /// Rebuild a log from a stored event slice, preserving each event's sequence
    /// number.
    ///
    /// This is the inverse of [`EventLog::events`]. The shadowing references
    /// (`CompactionSummary::range`, `CompactionPrune::shadowed_seq`) point at the
    /// same seqs the events carry, so reconstructing with those seqs reproduces the
    /// identical Surface, [`EventLog::resolve`] output and lock state — this is what
    /// makes an event log round-trip through disk replay-deterministic ([Invariant
    /// #1]). Future [`EventLog::next`] assignment starts above the stored max so new
    /// appends never collide with the reconstructed seqs.
    pub fn from_events(events: &[Event]) -> Self {
        let events: Vec<Event> = events.to_vec();
        let mut seq_index = HashMap::with_capacity(events.len());
        let mut next_seq: SeqNo = 0;
        for (i, event) in events.iter().enumerate() {
            let seq = event.seq();
            seq_index.insert(seq, i);
            next_seq = next_seq.max(seq).saturating_add(1);
        }
        let surface = Self::replay(&events).into_inner();
        // A lock is open iff the last lifecycle event is an unclosed CompactionStart.
        let mut locked = false;
        for event in &events {
            match event {
                Event::CompactionStart { .. } => locked = true,
                Event::CompactionEnd { .. } => locked = false,
                _ => {}
            }
        }
        EventLog { events, next_seq, seq_index, surface, locked }
    }

    /// All events in the log, in append order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// The live surface (ordered visible node sequence numbers).
    pub fn surface(&self) -> Surface {
        Surface(self.surface.clone())
    }

    /// The number of visible nodes on the surface.
    pub fn surface_len(&self) -> usize {
        self.surface.len()
    }

    /// Whether a compaction lock is currently held.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// The context window from the most recent [`Event::RequestContext`], if any.
    pub fn context_window(&self) -> Option<u64> {
        self.events.iter().rev().find_map(|e| match e {
            Event::RequestContext { context_window, .. } => Some(*context_window),
            _ => None,
        })
    }

    /// The most recent request envelope (system prompt + tool schemas), if any.
    pub fn last_envelope(&self) -> Option<(&str, &str)> {
        self.events.iter().rev().find_map(|e| match e {
            Event::RequestHeader { system_prompt, tool_schemas, .. } => Some((system_prompt.as_str(), tool_schemas.as_str())),
            _ => None,
        })
    }

    // --- Typed append helpers (assign sequence numbers, maintain the surface) -

    /// Append a [`Event::TurnStart`] and return its sequence number.
    pub fn append_turn_start(&mut self, turn: u64) -> SeqNo {
        let seq = self.next();
        self.append(Event::TurnStart { seq, turn })
    }

    /// Append a [`Event::TurnEnd`] and return its sequence number.
    pub fn append_turn_end(&mut self, turn: u64, reason: TurnEndReason) -> SeqNo {
        let seq = self.next();
        self.append(Event::TurnEnd { seq, turn, reason })
    }

    /// Append a [`Event::StepStart`] and return its sequence number.
    pub fn append_step_start(&mut self, turn: u64, step: u64) -> SeqNo {
        let seq = self.next();
        self.append(Event::StepStart { seq, turn, step })
    }

    /// Append a [`Event::UserMessage`] node and return its sequence number.
    pub fn append_user(&mut self, text: impl Into<String>) -> SeqNo {
        self.append_user_with_images(text, Vec::new())
    }

    /// Append a [`Event::UserMessage`] node carrying attached images.
    pub fn append_user_with_images(&mut self, text: impl Into<String>, images: Vec<ImageAttachment>) -> SeqNo {
        let seq = self.next();
        self.append(Event::UserMessage { seq, text: text.into(), images })
    }

    /// Append an [`Event::AssistantMessage`] node and return its sequence number.
    pub fn append_assistant(&mut self, content: Option<String>, tool_calls: Option<Vec<ToolCall>>) -> SeqNo {
        let seq = self.next();
        self.append(Event::AssistantMessage { seq, content, tool_calls })
    }

    /// Append a [`Event::AssistantThinking`] record (log metadata, not a node). One
    /// call per contiguous thinking phase, so the log is not one event per streamed
    /// token.
    pub fn append_assistant_thinking(&mut self, text: impl Into<String>) -> SeqNo {
        let seq = self.next();
        self.append(Event::AssistantThinking { seq, text: text.into() })
    }

    /// Append a [`Event::ToolResult`] node and return its sequence number.
    pub fn append_tool_result(&mut self, tool_call_id: impl Into<String>, content: impl Into<String>) -> SeqNo {
        self.append_tool_result_with_meta(tool_call_id, content, None)
    }

    /// Append a [`Event::ToolResult`] carrying **presentation metadata** (see the event variant).
    pub fn append_tool_result_with_meta(
        &mut self,
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        meta: Option<serde_json::Value>,
    ) -> SeqNo {
        let seq = self.next();
        self.append(Event::ToolResult { seq, tool_call_id: tool_call_id.into(), content: content.into(), meta })
    }

    /// Append a [`Event::RequestHeader`] envelope (log only).
    pub fn append_request_header(&mut self, system_prompt: impl Into<String>, tool_schemas: impl Into<String>) -> SeqNo {
        let seq = self.next();
        self.append(Event::RequestHeader { seq, system_prompt: system_prompt.into(), tool_schemas: tool_schemas.into() })
    }

    /// Append a [`Event::RequestContext`] envelope (log only).
    pub fn append_request_context(&mut self, context_window: u64) -> SeqNo {
        let seq = self.next();
        self.append(Event::RequestContext { seq, context_window })
    }

    /// Append a [`Event::UsageCommit`] record (log only) so the cumulative token
    /// usage survives a persist → reload cycle.
    pub fn append_usage_commit(&mut self, usage: Usage) -> SeqNo {
        let seq = self.next();
        self.append(Event::UsageCommit { seq, usage })
    }

    /// Begin a compaction: append a lock-bearing [`Event::CompactionStart`] and
    /// return its sequence number and the lock id. Returns `None` if a lock is
    /// already held (a concurrent compaction is in progress).
    ///
    /// The returned id lets the caller close the exact same lock with the matching
    /// `CompactionSummary`/`CompactionEnd` (both of which carry the id), so a
    /// failed compaction can never leak the lock.
    pub fn append_compaction_start(&mut self, turn: u64) -> Option<(SeqNo, Uuid)> {
        if self.locked {
            return None;
        }
        let seq = self.next();
        self.locked = true;
        let id = Uuid::new_v4();
        self.append(Event::CompactionStart { seq, id, turn });
        Some((seq, id))
    }

    /// Record a Stage-2 summary: append a [`Event::CompactionSummary`] node,
    /// shadow the given inclusive surface range with it in place, and release the
    /// lock. Returns the sequence number of the new summary node.
    pub fn append_compaction_summary(
        &mut self,
        id: Uuid,
        _turn: u64,
        range: (SeqNo, SeqNo),
        text: impl Into<String>,
        shadowed_price: u64,
        provider: impl Into<String>,
        model: impl Into<String>,
        max_tokens: u64,
        usage: Option<Usage>,
    ) -> SeqNo {
        let seq = self.next();
        self.shadow_range(range.0, range.1, seq);
        self.locked = false;
        self.append(Event::CompactionSummary {
            seq,
            id,
            summary: SummaryMeta { range, text: text.into(), provider: provider.into(), model: model.into(), max_tokens },
            shadowed_price,
            usage,
        });
        seq
    }

    /// Record a Stage-1 prune: append a [`Event::CompactionPrune`] node, shadow
    /// the given tool-result sequence number with the truncated content in place,
    /// and return the new node's sequence number.
    pub fn append_compaction_prune(
        &mut self,
        id: Uuid,
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        shadowed_seq: SeqNo,
        shadowed_price: u64,
    ) -> SeqNo {
        let seq = self.next();
        self.shadow_single(shadowed_seq, seq);
        self.append(Event::CompactionPrune {
            seq,
            id,
            pruned: vec![PrunedTool { tool_call_id: tool_call_id.into(), content: content.into() }],
            shadowed_seq,
            shadowed_price,
        });
        seq
    }

    /// Complete a compaction: append a [`Event::CompactionEnd`]. If `error` is
    /// set the lock is still released (a failed compaction must never leak the
    /// lock).
    pub fn append_compaction_end(&mut self, id: Uuid, turn: u64, error: Option<String>) -> SeqNo {
        let seq = self.next();
        self.locked = false;
        self.append(Event::CompactionEnd { seq, id, turn, error })
    }

    /// Append a [`Event::GoalChange`] (a full goal snapshot write). This is metadata
    /// (like [`Event::TurnEnd`]): it is never added to the surface and never resolved
    /// to a message the model sees.
    pub fn append_goal_change(&mut self, change: GoalChangePayload) -> SeqNo {
        let seq = self.next();
        self.append(Event::GoalChange { seq, change })
    }

    /// Append a [`Event::AttributedGoalMessage`] (a goal continuation prompt). It is a
    /// conversation node, so it is added to the surface and folded by `resolve()`.
    pub fn append_attributed_goal_message(&mut self, msg: AttributedGoalMessage) -> SeqNo {
        let seq = self.next();
        self.append(Event::AttributedGoalMessage { seq, msg })
    }

    // --- Todo derivation -------------------------------------------------------

    /// The agent's current task list, folded from the log.
    ///
    /// Each [`Event::TodoWrite`] carries the *whole* list (last-write-wins), and a
    /// [`Event::TurnStart`] clears it **only when the turn that just ended finished
    /// cleanly** ([`TurnEndReason::Completed`]): the checklist belongs to the work, and a
    /// finished plan must not leak into the next turn. A turn the operator stopped, that
    /// blocked or ran out of tokens, or that never ended at all — the harness died
    /// mid-turn, which is the restart-and-say-"continue" case — leaves its list standing,
    /// because the work it describes is unfinished. This is the same fold the live session
    /// projection applies, so a replayed log and a running session agree.
    pub fn todos(&self) -> Vec<TodoItem> {
        let mut todos: Vec<TodoItem> = Vec::new();
        // Whether the turn that just ended finished cleanly. A fresh log has no `TurnEnd`
        // yet, so the initial value only has to mean "nothing to retire".
        let mut finished_cleanly = false;
        for event in &self.events {
            match event {
                Event::TurnEnd { reason, .. } => finished_cleanly = *reason == TurnEndReason::Completed,
                Event::TurnStart { .. } => {
                    if finished_cleanly {
                        todos.clear();
                    }
                    finished_cleanly = false;
                }
                Event::TodoWrite { todos: written, .. } => todos = written.clone(),
                _ => {}
            }
        }
        todos
    }

    /// Append a [`Event::TodoWrite`] (the agent's whole task list) and return its
    /// sequence number. Metadata: it never becomes a surface node.
    pub fn append_todo_write(&mut self, todos: Vec<TodoItem>) -> SeqNo {
        let seq = self.next();
        self.append(Event::TodoWrite { seq, todos })
    }

    // --- Pending agent input (the inbox) ---------------------------------------

    /// The two pending-message lists (and whether a stop is holding them), folded from the log.
    ///
    /// Computed on read rather than cached, like [`EventLog::todos`]: the inbox is a fold over a
    /// handful of splices between two claims, and a cache would be one more thing a restore has to
    /// get right.
    pub fn inbox(&self) -> InboxState {
        let mut state = InboxState::default();
        for event in &self.events {
            match event {
                Event::InboxSpliced { target, start, removed, inserted, canceled, .. } => {
                    state.apply(&InboxSplice {
                        target: *target,
                        start: *start,
                        removed: *removed,
                        inserted: inserted.clone(),
                        canceled: *canceled,
                    });
                }
                Event::InboxHeld { held, .. } => state.held = *held,
                _ => {}
            }
        }
        state
    }

    /// Append a normalized inbox splice and return its sequence number. Metadata: pending input is
    /// not a surface node — it enters the transcript only when it is claimed and appended as a user
    /// message.
    pub fn append_inbox_splice(&mut self, splice: InboxSplice) -> SeqNo {
        let seq = self.next();
        self.append(Event::InboxSpliced {
            seq,
            target: splice.target,
            start: splice.start,
            removed: splice.removed,
            inserted: splice.inserted,
            canceled: splice.canceled,
        })
    }

    /// Record that the inbox is now **held** (a stop) or released (the operator asking for work).
    ///
    /// Metadata, like the splices: the hold is not a message. Recording it only when it changes
    /// keeps the log free of a hold event per turn, and makes the fold's last-write-wins rule do
    /// the rest.
    pub fn append_inbox_hold(&mut self, held: bool) -> Option<SeqNo> {
        if self.inbox().held == held {
            return None;
        }
        let seq = self.next();
        Some(self.append(Event::InboxHeld { seq, held }))
    }

    // --- Goal derivation (mirror last_envelope / context_window / is_locked) -----

    /// The most recent [`GoalChangePayload`] for `goal_id`, if any.
    pub fn goal_change(&self, goal_id: &GoalId) -> Option<GoalChangePayload> {
        self.events.iter().rev().find_map(|e| match e {
            Event::GoalChange { change, .. } if &change.goal_id == goal_id => Some(change.clone()),
            _ => None,
        })
    }

    /// The [`GoalChangePayload`] for `goal_id` persisted at exactly `revision`, if any
    /// such revision was written. `None` when that revision was never persisted (a
    /// historical read against a log that has moved past, or never reached, it).
    pub fn goal_change_at(&self, goal_id: &GoalId, revision: u32) -> Option<GoalChangePayload> {
        self.events.iter().rev().find_map(|e| match e {
            Event::GoalChange { change, .. }
                if &change.goal_id == goal_id && change.revision == revision => Some(change.clone()),
            _ => None,
        })
    }

    /// The latest [`GoalChangePayload`] for every known goal, in creation order.
    pub fn goals(&self) -> Vec<GoalChangePayload> {
        let mut latest: HashMap<GoalId, (usize, GoalChangePayload)> = HashMap::new();
        let mut order: Vec<GoalId> = Vec::new();
        for e in &self.events {
            if let Event::GoalChange { change, .. } = e {
                // The position is fixed by the goal's *first* appearance so repeated
                // revisions for the same goal never move it down the list.
                let pos = latest
                    .get(&change.goal_id)
                    .map(|&(p, _)| p)
                    .unwrap_or_else(|| {
                        order.push(change.goal_id.clone());
                        order.len() - 1
                    });
                latest.insert(change.goal_id.clone(), (pos, change.clone()));
            }
        }
        let mut out: Vec<(GoalId, (usize, GoalChangePayload))> = latest.into_iter().collect();
        out.sort_by_key(|&(_, (pos, _))| pos);
        out.into_iter().map(|(_, (_, change))| change).collect()
    }

    /// Every [`GoalChangePayload`] whose revision is newer than `revision_by_id`
    /// (a missing goal counts as revision `0`, so a brand-new goal is included),
    /// most recent first. Used by clients to fetch goal changes since last sync.
    pub fn goals_since(&self, revision_by_id: &HashMap<GoalId, u32>) -> Vec<(GoalChangePayload, SeqNo)> {
        self.events.iter().rev().filter_map(|e| match e {
            Event::GoalChange { seq, change } => {
                let older = revision_by_id.get(&change.goal_id).copied().unwrap_or(0);
                if change.revision > older {
                    Some((change.clone(), *seq))
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect()
    }

    /// All [`AttributedGoalMessage`]s in append order, paired with their sequence number.
    pub fn attributed_goal_messages(&self) -> Vec<(AttributedGoalMessage, SeqNo)> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::AttributedGoalMessage { seq, msg } => Some((msg.clone(), *seq)),
                _ => None,
            })
            .collect()
    }

    // --- Internals -----------------------------------------------------------

    fn next(&mut self) -> SeqNo {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    fn append(&mut self, event: Event) -> SeqNo {
        let seq = event.seq();
        let index = self.events.len();
        self.seq_index.insert(seq, index);
        if event.is_node() && !self.surface.contains(&seq) {
            self.surface.push(seq);
        }
        self.events.push(event);
        seq
    }

    /// Locate the surface position of a sequence number, if still visible.
    fn surface_pos(&self, seq: SeqNo) -> Option<usize> {
        self.surface.iter().position(|&s| s == seq)
    }

    /// Shadow a single node in place with `replacement`.
    fn shadow_single(&mut self, from: SeqNo, replacement: SeqNo) {
        if let Some(pos) = self.surface_pos(from) {
            self.surface[pos] = replacement;
        }
    }

    /// Shadow an inclusive `[from, to]` range of the surface in place with a
    /// single `replacement` node (preserving surface order).
    fn shadow_range(&mut self, from: SeqNo, to: SeqNo, replacement: SeqNo) {
        let Some(from_pos) = self.surface_pos(from) else { return };
        let to_pos = self.surface_pos(to).unwrap_or(from_pos);
        if to_pos >= from_pos && to_pos < self.surface.len() {
            self.surface.splice(from_pos..=to_pos, std::iter::once(replacement));
        }
    }

    // --- Replay + resolve ----------------------------------------------------

    /// Deterministically rebuild the surface from a slice of events.
    ///
    /// This walks the events in order and reproduces every [`EventLog`] append
    /// and shadow operation, so the returned surface is identical to the live
    /// one for the same event history ([Invariant #1]). Metadata events are
    /// ignored for the surface; conversation nodes are appended and shadowed
    /// ranges are collapsed in place.
    pub fn replay(events: &[Event]) -> Surface {
        let mut surface: Vec<SeqNo> = Vec::new();

        let pos = |surface: &[SeqNo], seq: SeqNo| surface.iter().position(|&s| s == seq);

        for event in events {
            match event {
                Event::CompactionSummary { seq, summary, .. } => {
                    let from_pos = match pos(&surface, summary.range.0) {
                        Some(p) => p,
                        None => continue,
                    };
                    let to_pos = pos(&surface, summary.range.1).unwrap_or(from_pos);
                    if to_pos >= from_pos && to_pos < surface.len() {
                        surface.splice(from_pos..=to_pos, std::iter::once(*seq));
                    }
                }
                Event::CompactionPrune { seq, shadowed_seq, .. } => {
                    if let Some(p) = pos(&surface, *shadowed_seq) {
                        surface[p] = *seq;
                    }
                }
                e if e.is_node() => {
                    let seq = e.seq();
                    if !surface.contains(&seq) {
                        surface.push(seq);
                    }
                }
                _ => {}
            }
        }
        Surface(surface)
    }

    /// Every **conversation node** in the log, in order, as the message it carries.
    ///
    /// This is the conversation **as it happened**, where [`EventLog::resolve`] is the *model's*
    /// view: a node a compaction later shadowed is still here, with the content it was written
    /// with, because the reader watched it — the pass rewrote the next request, not the record. The
    /// compaction nodes themselves ([`Event::CompactionSummary`] / [`Event::CompactionPrune`]) are
    /// context for the model rather than conversation, so they are in neither list.
    ///
    /// The sequence numbers are the log's, so a row derived from this lines up with the surface's.
    pub fn history(&self) -> Vec<(SeqNo, Message)> {
        let mut out: Vec<(SeqNo, Message)> = Vec::new();
        for event in &self.events {
            if matches!(event, Event::CompactionSummary { .. } | Event::CompactionPrune { .. }) || !event.is_node() {
                continue;
            }
            let mut messages = Vec::new();
            node_to_message(event, &mut messages);
            if let Some(message) = messages.into_iter().next() {
                out.push((event.seq(), message));
            }
        }
        out
    }

    /// Resolve the live surface to the ordered list of messages the model sends
    /// (and the UI renders). A shadowed `<compacted-summary>` node resolves to a
    /// user message carrying the consolidated checkpoint; a pruned node resolves
    /// to its truncated tool result.
    pub fn resolve(&self) -> Vec<Message> {
        let mut out = Vec::with_capacity(self.surface.len());
        for &seq in &self.surface {
            if let Some(event) = self.seq_index.get(&seq).and_then(|&i| self.events.get(i)) {
                node_to_message(event, &mut out);
            }
        }
        out
    }
}

/// Fold one surface node into `out` as one or more messages.
fn node_to_message(event: &Event, out: &mut Vec<Message>) {
    match event {
        Event::UserMessage { text, images, .. } => {
            // The image parts are *file references*: the request builder inlines them as data URLs
            // (`Message::inline_images`), so the transcript projection itself stays pure and cheap.
            if images.is_empty() {
                out.push(Message::user(text.clone()));
            } else {
                let parts = images
                    .iter()
                    .map(|image| {
                        harness_client::api::ImagePart::file(&image.path, &image.media_type, image.width, image.height, image.bytes)
                    })
                    .collect();
                out.push(Message::user_with_images(text.clone(), parts));
            }
        }
        // An assistant node may be content-only, tool-call-only, or both: the
        // standard OpenAI shape for a tool request is `content == None` with a
        // non-empty `tool_calls`, so the calls are attached whenever present
        // (empty) regardless of content.
        Event::AssistantMessage { content, tool_calls, .. } => {
            let mut m = Message::assistant(content.clone());
            if let Some(calls) = tool_calls.clone() {
                if !calls.is_empty() {
                    m.tool_calls = Some(calls);
                }
            }
            out.push(m);
        }
        Event::ToolResult { tool_call_id, content, .. } => out.push(Message::tool_result(tool_call_id, content.clone())),
        // A goal continuation prompt folds to a `user` row carrying attribution
        // (`name = "goal:{id}@{revision}"`) so the model knows which goal's
        // instruction it is acting on.
        Event::AttributedGoalMessage { msg, .. } => {
            let name = format!("goal:{}@{}", msg.goal_id, msg.revision);
            out.push(Message::attributed_user(msg.text.clone(), name));
        }
        Event::CompactionSummary { summary, .. } => {
            let text = format!("<compacted-summary>{}</compacted-summary>", summary.text);
            out.push(Message::user(text));
        }
        Event::CompactionPrune { pruned, .. } => {
            for p in pruned {
                out.push(Message::tool_result(&p.tool_call_id, p.content.clone()));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn user_assistant_tool_nodes_are_appended_in_order() {
        let mut log = EventLog::new();
        let u = log.append_user("read the file");
        let a = log.append_assistant(None, Some(vec![]));
        let t = log.append_tool_result("call_1", "contents");
        let surface = log.surface();
        assert_eq!(surface.seqs(), &[u, a, t]);
        assert_eq!(log.resolve(), vec![Message::user("read the file"), Message::assistant(None), Message::tool_result("call_1", "contents")]);
    }

    #[test]
    fn metadata_events_are_not_on_the_surface() {
        let mut log = EventLog::new();
        log.append_turn_start(0);
        log.append_step_start(0, 0);
        let u = log.append_user("hi");
        log.append_turn_end(0, TurnEndReason::Completed);
        assert_eq!(log.surface().len(), 1);
        assert_eq!(log.surface().seqs(), &[u]);
    }

    #[test]
    fn todo_write_is_metadata_and_folds_last_write_wins() {
        // A task list is metadata: it never becomes a conversation node the model sees,
        // each write replaces the whole list, and a turn that finished cleanly retires it
        // (the previous turn's plan is not the next turn's work). An *interrupted* turn is
        // the exception that keeps it — see
        // `an_interrupted_turn_keeps_its_task_list_into_the_next_turn`.
        let mut log = EventLog::new();
        let u = log.append_user("hi");
        log.append_turn_start(0);
        let first = vec![
            TodoItem { content: "one".into(), status: TodoStatus::Pending },
            TodoItem { content: "two".into(), status: TodoStatus::InProgress },
        ];
        log.append_todo_write(first.clone());
        assert_eq!(log.todos(), first, "the first list is projected");
        assert_eq!(log.surface().seqs(), &[u], "todos are metadata, not a node");
        assert_eq!(log.resolve().len(), 1, "and never reach the model");

        // A second write replaces the whole list (no merge, no ids).
        let second = vec![
            TodoItem { content: "one".into(), status: TodoStatus::Completed },
            TodoItem { content: "two".into(), status: TodoStatus::Completed },
            TodoItem { content: "three".into(), status: TodoStatus::Pending },
        ];
        log.append_todo_write(second.clone());
        assert_eq!(log.todos(), second);
        log.append_turn_end(0, TurnEndReason::Completed);
        assert_eq!(log.todos(), second, "a finished list stays visible for review");

        // …and the turn after that clean finish starts clean.
        log.append_turn_start(1);
        assert!(log.todos().is_empty(), "a cleanly finished turn is retired by the next one");

        // The snapshot round-trips through serde (the log is persisted as YAML/JSON).
        let encoded = serde_json::to_string(log.events()).unwrap();
        let decoded: Vec<Event> = serde_json::from_str(&encoded).unwrap();
        let restored = EventLog::from_events(&decoded);
        assert!(restored.todos().is_empty(), "the cleared projection replays the same way");
    }

    #[test]
    fn an_interrupted_turn_keeps_its_task_list_into_the_next_turn() {
        // The checklist belongs to the **work**, not to the boundary: only a turn that
        // finished cleanly retires it. A stopped turn — or one the process never closed
        // because the harness died mid-turn, which is the restart-and-say-"continue" case
        // — leaves its list standing, so the operator who reconnects still sees the plan.
        let list = vec![
            TodoItem { content: "one".into(), status: TodoStatus::Completed },
            TodoItem { content: "two".into(), status: TodoStatus::InProgress },
        ];

        // (a) The operator stopped the turn.
        let mut log = EventLog::new();
        log.append_turn_start(0);
        log.append_todo_write(list.clone());
        log.append_turn_end(0, TurnEndReason::Aborted);
        log.append_turn_start(1);
        assert_eq!(log.todos(), list, "a stopped turn keeps its unfinished plan");

        // (b) The process died mid-turn: no `TurnEnd` at all, and the next `TurnStart` is
        // the continuation the restart opened.
        let mut log = EventLog::new();
        log.append_turn_start(0);
        log.append_todo_write(list.clone());
        log.append_turn_start(1);
        assert_eq!(log.todos(), list, "a turn the process never closed keeps its plan");

        // (c) Once that continuation finishes cleanly, the turn after it does clear.
        log.append_turn_end(1, TurnEndReason::Completed);
        log.append_turn_start(2);
        assert!(log.todos().is_empty(), "a cleanly finished turn clears the checklist");
    }

    #[test]
    fn usage_commit_is_metadata_and_round_trips_through_serde() {
        // The persisted token usage must not appear as a conversation node, and
        // it has to survive the YAML round-trip the database stores it through.
        let mut log = EventLog::new();
        let u = log.append_user("hi");
        let usage = Usage {
            prompt_tokens: 16,
            completion_tokens: 37,
            total_tokens: 53,
            cache_read_tokens: 4,
            cache_write_tokens: 1,
        };
        let seq = log.append_usage_commit(usage.clone());
        assert_eq!(log.surface().seqs(), &[u], "usage is metadata, not a node");

        let encoded = serde_json::to_string(log.events()).unwrap();
        let decoded: Vec<Event> = serde_json::from_str(&encoded).unwrap();
        let restored = decoded.iter().find_map(|e| match e {
            Event::UsageCommit { seq: s, usage } => Some((*s, usage)),
            _ => None,
        });
        assert_eq!(restored, Some((seq, &usage)));
    }

    #[test]
    fn assistant_thinking_is_metadata_that_round_trips() {
        // Thinking is persisted for the UI but is not a conversation node: it never
        // reaches the model, and it survives the YAML round trip the database stores.
        let mut log = EventLog::new();
        let u = log.append_user("hi");
        let seq = log.append_assistant_thinking("pondering");
        assert_eq!(log.surface().seqs(), &[u], "thinking is metadata, not a node");
        assert_eq!(log.resolve().len(), 1, "and never reaches the model");

        let encoded = serde_json::to_string(log.events()).unwrap();
        let decoded: Vec<Event> = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.iter().any(|e| matches!(
            e,
            Event::AssistantThinking { seq: s, text } if *s == seq && text == "pondering"
        )));
    }

    #[test]
    fn summary_shadows_a_range_in_place_preserving_order() {
        let mut log = EventLog::new();
        let u1 = log.append_user("early question");
        let _a1 = log.append_assistant(Some("thinking".into()), Some(vec![]));
        let t1 = log.append_tool_result("c1", "big result");
        let u2 = log.append_user("next question");
        let a2 = log.append_assistant(Some("final".into()), None);

        let id = Uuid::new_v4();
        let seq = log.append_compaction_summary(
            id, 0,
            (u1, t1), // shadow only the early span, keeping u2 and a2
            "consolidated checkpoint".to_string(),
            999, "fake-provider", "fake-model", 8192, None,
        );

        let surface = log.surface();
        // The five original nodes collapse to: [summary, u2, a2].
        assert_eq!(surface.seqs(), &[seq, u2, a2]);
        let messages = log.resolve();
        assert_eq!(messages.len(), 3);
        assert!(matches!(messages[0], Message { ref content, .. } if content.as_deref() == Some("<compacted-summary>consolidated checkpoint</compacted-summary>")));
        assert!(!log.is_locked());
    }

    #[test]
    fn history_keeps_the_nodes_a_summary_shadowed() {
        // The regression behind a restarted session losing its own history: `resolve()` is the
        // *model's* transcript, where a compacted span has become a checkpoint, while `history()` is
        // the conversation **as it happened** — the browser's rows are cut from the latter, so the
        // turns the reader watched are still there after a reload.
        let mut log = EventLog::new();
        let u1 = log.append_user("early question");
        let a1 = log.append_assistant(Some("early answer".into()), None);
        let t1 = log.append_tool_result("c1", "big result");
        let u2 = log.append_user("next question");
        let a2 = log.append_assistant(Some("final".into()), None);
        let id = Uuid::new_v4();
        let summary = log.append_compaction_summary(
            id, 0, (u1, t1), "consolidated checkpoint".to_string(), 999, "p", "m", 8192, None,
        );

        // The model's view: the span is one checkpoint node.
        assert_eq!(log.surface().seqs(), &[summary, u2, a2]);
        assert_eq!(log.resolve().len(), 3, "summary + the two kept nodes");

        // The conversation's: every node that was written, in order, with the checkpoint left out
        // (it is context for the model, not something the reader watched).
        let history = log.history();
        assert_eq!(history.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), vec![u1, a1, t1, u2, a2]);
        assert_eq!(history[0].1.content.as_deref(), Some("early question"));
        assert_eq!(history[2].1.content.as_deref(), Some("big result"), "the content as written");
        assert!(!history.iter().any(|(_, message)| message.content.as_deref().unwrap_or_default().contains("compacted-summary")));

        // A prune is the same story: the shadowed node keeps its original text for the reader.
        let mut pruned = EventLog::new();
        let user = pruned.append_user("do it");
        let tool = pruned.append_tool_result("c1", "x".repeat(60_000));
        let _ = pruned.append_compaction_prune(Uuid::new_v4(), "c1", "TRUNCATED".to_string(), tool, 4240);
        assert_eq!(pruned.history().iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), vec![user, tool]);
        assert_eq!(pruned.history()[1].1.content.as_deref().map(|text| text.len()), Some(60_000));
    }

    #[test]
    fn prune_replaces_a_single_node_in_place() {
        let mut log = EventLog::new();
        let u = log.append_user("do it");
        let a = log.append_assistant(Some("ok".into()), Some(vec![]));
        let t = log.append_tool_result("c1", "x".repeat(60_000));
        let after = log.append_tool_result("c2", "second");

        let id = Uuid::new_v4();
        let seq = log.append_compaction_prune(id, "c1", "TRUNCATED".to_string(), t, 4240);

        assert_eq!(log.surface().seqs(), &[u, a, seq, after]);
        let messages = log.resolve();
        assert_eq!(messages[2], Message::tool_result("c1", "TRUNCATED"));
    }

    #[test]
    fn replay_reproduces_the_same_surface() {
        let mut log = EventLog::new();
        log.append_turn_start(0);
        let u1 = log.append_user("q1");
        log.append_step_start(0, 0);
        let _t1 = log.append_tool_result("c1", "r1");
        let _u2 = log.append_user("q2");
        let id = Uuid::new_v4();
        let _ = log.append_compaction_summary(id, 0, (u1, _t1), "checkpoint".to_string(), 100, "p".to_string(), "m".to_string(), 8192, None);
        let _a2 = log.append_assistant(Some("final".into()), None);
        log.append_turn_end(0, TurnEndReason::Completed);

        let live = log.surface();
        let replayed = EventLog::replay(log.events());
        assert_eq!(replayed, live);
        assert_eq!(replayed.seqs(), log.surface().seqs());
    }

    #[test]
    fn lock_is_released_on_end_even_after_a_failed_start() {
        let mut log = EventLog::new();
        assert!(log.append_compaction_start(0).is_some());
        assert!(log.append_compaction_start(0).is_none(), "concurrent compaction is rejected");
        // A failed compaction still releases the lock.
        log.append_compaction_end(Uuid::new_v4(), 0, Some("summarization failed".into()));
        assert!(!log.is_locked());
        assert!(log.append_compaction_start(0).is_some());
    }

    #[test]
    fn context_window_and_envelope_are_read_from_the_tail() {
        let mut log = EventLog::new();
        assert_eq!(log.context_window(), None);
        log.append_request_header("system", "schemas");
        log.append_request_context(262_144);
        assert_eq!(log.context_window(), Some(262_144));
        assert_eq!(log.last_envelope(), Some(("system", "schemas")));
    }

    #[test]
    fn goal_change_is_metadata_not_a_surface_node() {
        let mut log = EventLog::new();
        let u = log.append_user("hi");
        let gc = log.append_goal_change(GoalChangePayload {
            goal_id: "g1".into(),
            revision: 1,
            objective: "do the thing".into(),
            phase: GoalPhase::Active,
            origin: GoalOrigin::Agent,
            blocker: None,
            max_goal_rounds: 64,
            rounds_started: 1,
            updated: 1,
        });
        assert_eq!(log.surface().seqs(), &[u], "a GoalChange must not become a surface node");
        // The GoalChange is still in the log (seq 1, user was seq 0) and replay-deterministic.
        assert_eq!(gc, 1);
        let replayed = EventLog::replay(log.events());
        assert_eq!(replayed.seqs(), log.surface().seqs());
    }

    #[test]
    fn a_legacy_goal_payload_without_origin_loads_as_user() {
        // A log written before `origin` existed must still deserialize. The conservative
        // default is User: the agent gets the narrower authority and user goals keep
        // priority.
        let json = r#"{"goal_id":"g1","revision":1,"objective":"old","phase":"active","blocker":null,"max_goal_rounds":0,"rounds_started":0,"updated":1}"#;
        let payload: GoalChangePayload = serde_json::from_str(json).expect("a legacy payload deserializes");
        assert_eq!(payload.origin, GoalOrigin::User, "missing origin defaults to user");
        // And an explicit origin round-trips through the wire form.
        let agent = GoalChangePayload { origin: GoalOrigin::Agent, ..payload };
        let back: GoalChangePayload = serde_json::from_str(&serde_json::to_string(&agent).unwrap()).unwrap();
        assert_eq!(back.origin, GoalOrigin::Agent);
    }

    #[test]
    fn attributed_goal_message_is_a_node_and_folds_to_attributed_user_row() {
        let mut log = EventLog::new();
        let am = log.append_attributed_goal_message(AttributedGoalMessage {
            goal_id: "g1".into(),
            revision: 3,
            round: 2,
            text: "Continue".into(),
            turn: 0,
            step: 0,
        });
        let surface = log.surface();
        assert_eq!(surface.seqs(), &[am]);
        let messages = log.resolve();
        assert_eq!(messages.len(), 1);
        // A user row carrying the text with attribution goal:g1@3.
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content.as_deref(), Some("Continue"));
        assert_eq!(messages[0].name.as_deref(), Some("goal:g1@3"));
    }

    #[test]
    fn goal_change_derivation_reads_latest_per_goal() {
        let mut log = EventLog::new();
        let t0 = |log: &mut EventLog, id: &str, rev: u32| {
            log.append_goal_change(GoalChangePayload {
                goal_id: id.into(),
                revision: rev,
                objective: format!("obj {id} v{rev}"),
                phase: GoalPhase::Active,
                origin: GoalOrigin::Agent,
                blocker: None,
                max_goal_rounds: 8,
                rounds_started: rev as u64,
                updated: rev as i64,
            })
        };
        // Two goals; the second bumps revision twice.
        let _a1 = t0(&mut log, "a", 1);
        let b1 = t0(&mut log, "b", 1);
        let a2 = t0(&mut log, "a", 2);
        assert_eq!(a2, 2);
        let gid_a = "a".to_string();
        let gid_b = "b".to_string();
        assert_eq!(log.goal_change(&gid_a), Some(GoalChangePayload { goal_id: "a".into(), revision: 2, objective: "obj a v2".into(), phase: GoalPhase::Active, origin: GoalOrigin::Agent, blocker: None, max_goal_rounds: 8, rounds_started: 2, updated: 2 }));
        assert_eq!(log.goal_change(&gid_b).unwrap().revision, 1);
        // goal_change_at fetches the snapshot persisted at an exact revision.
        assert_eq!(log.goal_change_at(&gid_a, 1).unwrap().revision, 1);
        assert_eq!(log.goal_change_at(&gid_a, 2).unwrap().revision, 2);
        // A revision that was never persisted is None.
        assert!(log.goal_change_at(&gid_a, 9).is_none());
        // goals() returns the latest snapshot per goal, in creation order (a, then b).
        let goals = log.goals();
        assert_eq!(goals.len(), 2);
        assert_eq!(goals[0].goal_id, "a");
        assert_eq!(goals[1].goal_id, "b");
        // goals_since(0) yields every change, most recent first; the seqs are the append order.
        let since = log.goals_since(&Default::default());
        assert_eq!(since.len(), 3);
        assert_eq!(since[0].1, a2);
        assert_eq!(since[1].1, b1);
    }

    #[test]
    fn goals_since_skips_already_seen_revisions_and_includes_new_goals() {
        let mut log = EventLog::new();
        let t = |log: &mut EventLog, id: &str, rev: u32| {
            log.append_goal_change(GoalChangePayload {
                goal_id: id.into(),
                revision: rev,
                objective: "o".into(),
                phase: GoalPhase::Active,
                origin: GoalOrigin::Agent,
                blocker: None,
                max_goal_rounds: 0,
                rounds_started: rev as u64,
                updated: rev as i64,
            })
        };
        t(&mut log, "a", 1);
        t(&mut log, "b", 1);
        t(&mut log, "a", 2);
        // Last sync was a@1, b@1. Only a@2 is newer; the brand-new goal "c" (revision
        // 1 > the implicit 0) is included.
        t(&mut log, "c", 1);
        let seen = HashMap::from([("a".to_string(), 1), ("b".to_string(), 1)]);
        let since = log.goals_since(&seen);
        let ids: Vec<_> = since.iter().map(|(p, _)| p.goal_id.as_str()).collect();
        assert_eq!(ids, &["c", "a"], "only goals newer than the sync revision, most recent first");
    }

    #[test]
    fn attributed_goal_messages_are_returned_in_append_order() {
        let mut log = EventLog::new();
        let u = log.append_user("hi");
        let m1 = log.append_attributed_goal_message(AttributedGoalMessage { goal_id: "a".into(), revision: 1, round: 1, text: "x".into(), turn: 0, step: 0 });
        let _m2 = log.append_attributed_goal_message(AttributedGoalMessage { goal_id: "b".into(), revision: 2, round: 5, text: "y".into(), turn: 0, step: 0 });
        let msgs = log.attributed_goal_messages();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].0.goal_id, "a");
        assert_eq!(msgs[1].0.goal_id, "b");
        // The message nodes interleave with the conversation node on the surface.
        assert_eq!(log.surface().seqs(), &[u, m1, _m2]);
    }

    // --- Pending agent input ---------------------------------------------------

    fn pending(id: &str, text: &str) -> PendingMessage {
        PendingMessage { id: id.into(), text: text.into(), images: Vec::new(), source: PendingSource::User }
    }

    /// Append `inserted` to `target` by resolving and recording a splice, as a caller does.
    fn enqueue(log: &mut EventLog, target: InboxTarget, message: PendingMessage) {
        let state = log.inbox();
        let splice = state.splice(target, isize::MAX, 0, vec![message], false);
        log.append_inbox_splice(splice);
    }

    #[test]
    fn the_inbox_folds_splices_into_two_lists() {
        let mut log = EventLog::new();
        enqueue(&mut log, InboxTarget::NextTurn, pending("q1", "queued"));
        enqueue(&mut log, InboxTarget::NextStep, pending("s1", "steer"));
        enqueue(&mut log, InboxTarget::NextTurn, pending("q2", "queued too"));

        let inbox = log.inbox();
        assert_eq!(inbox.next_turn.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["q1", "q2"]);
        assert_eq!(inbox.next_step.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["s1"]);
        assert!(inbox.has_pending());
        assert_eq!(inbox.locate("s1"), Some((InboxTarget::NextStep, 0)));
        assert_eq!(inbox.locate("q2"), Some((InboxTarget::NextTurn, 1)));
        assert_eq!(inbox.locate("missing"), None);

        // Pending input is not a conversation node: the transcript is untouched until it is claimed.
        assert!(log.surface().seqs().is_empty());
        assert!(log.resolve().is_empty());
    }

    #[test]
    fn claiming_a_turn_takes_every_steer_and_exactly_one_queued_prompt() {
        // The scheduling contract: steering is delivered as a batch at the step boundary, queued
        // prompts one per turn — and never the other way round.
        let mut log = EventLog::new();
        enqueue(&mut log, InboxTarget::NextTurn, pending("q1", "first"));
        enqueue(&mut log, InboxTarget::NextTurn, pending("q2", "second"));
        enqueue(&mut log, InboxTarget::NextStep, pending("s1", "steer one"));
        enqueue(&mut log, InboxTarget::NextStep, pending("s2", "steer two"));

        let splices = log.inbox().claim_splices(InboxTarget::NextTurn);
        for splice in splices {
            log.append_inbox_splice(splice);
        }
        let after = log.inbox();
        assert!(after.next_step.is_empty(), "every steer was claimed");
        assert_eq!(after.next_turn.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["q2"], "one queued prompt per turn");

        // A step boundary inside the turn claims steering only, never the queue.
        enqueue(&mut log, InboxTarget::NextStep, pending("s3", "racing steer"));
        let splices = log.inbox().claim_splices(InboxTarget::NextStep);
        for splice in splices {
            log.append_inbox_splice(splice);
        }
        let after = log.inbox();
        assert!(after.next_step.is_empty());
        assert_eq!(after.next_turn.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["q2"], "the queued prompt is untouched");
    }

    #[test]
    fn a_splice_normalizes_positions_like_array_splice() {
        let mut state = InboxState { next_turn: vec![pending("a", "a"), pending("b", "b")], next_step: Vec::new(), held: false };
        // A negative offset counts from the end.
        let splice = state.splice(InboxTarget::NextTurn, -1, 1, vec![pending("c", "c")], false);
        assert_eq!((splice.start, splice.removed), (1, 1));
        state.apply(&splice);
        assert_eq!(state.next_turn.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a", "c"]);

        // An out-of-range position clamps to the end, and an oversized count to what is there.
        let splice = state.splice(InboxTarget::NextTurn, 99, 99, Vec::new(), false);
        assert_eq!((splice.start, splice.removed), (2, 0), "clamped, nothing removed");
        state.apply(&splice);
        assert_eq!(state.next_turn.len(), 2);
    }

    #[test]
    fn a_message_cannot_be_pending_in_both_lists() {
        let mut state = InboxState::default();
        let first = state.splice(InboxTarget::NextTurn, 0, 0, vec![pending("dup", "one")], false);
        state.apply(&first);
        // A second insertion of the same identity is dropped when the splice is applied.
        let second = state.splice(InboxTarget::NextStep, 0, 0, vec![pending("dup", "two")], false);
        state.apply(&second);
        assert_eq!(state.next_turn.len(), 1);
        assert!(state.next_step.is_empty(), "the duplicate never became pending");
    }

    #[test]
    fn an_explicit_cancel_marks_the_removed_messages() {
        let mut state = InboxState { next_turn: vec![pending("a", "a")], next_step: vec![pending("s", "s")], held: false };
        // Clearing is two splices, next-step before next-turn, and both are marked canceled.
        let steer = state.splice(InboxTarget::NextStep, 0, state.next_step.len(), Vec::new(), true);
        state.apply(&steer);
        let queued = state.splice(InboxTarget::NextTurn, 0, state.next_turn.len(), Vec::new(), true);
        state.apply(&queued);
        assert!(!state.has_pending());
        assert_eq!(steer.canceled, Some(true));
        assert_eq!(queued.canceled, Some(true));
    }

    #[test]
    fn the_inbox_round_trips_through_the_log() {
        // Editable and durable: a replay rebuilds exactly the pending lists, including a replace.
        let mut log = EventLog::new();
        enqueue(&mut log, InboxTarget::NextTurn, pending("q1", "original"));
        let state = log.inbox();
        let (target, index) = state.locate("q1").expect("pending");
        let splice = state.splice(target, index as isize, 1, vec![pending("q1", "edited")], false);
        log.append_inbox_splice(splice);

        let restored = EventLog::from_events(log.events());
        let inbox = restored.inbox();
        assert_eq!(inbox.next_turn.len(), 1);
        assert_eq!(inbox.next_turn[0].text, "edited");
    }

    #[test]
    fn a_held_inbox_claims_nothing_and_the_hold_survives_a_replay() {
        // "Stop means stopped" has to cover the pending input, and it has to survive the restart a
        // stop usually precedes: the hold is part of the fold, not engine state.
        let mut log = EventLog::new();
        enqueue(&mut log, InboxTarget::NextTurn, pending("q1", "queued"));
        enqueue(&mut log, InboxTarget::NextStep, pending("s1", "steer"));

        // Released (the default): both boundaries claim.
        assert!(!log.inbox().held);
        assert_eq!(log.inbox().claim_splices(InboxTarget::NextTurn).len(), 2);
        assert_eq!(log.inbox().claim_splices(InboxTarget::NextStep).len(), 1);

        // Held: nothing is claimed at either boundary, and the messages stay pending.
        assert!(log.append_inbox_hold(true).is_some());
        assert!(log.inbox().held);
        assert!(log.inbox().claim_splices(InboxTarget::NextTurn).is_empty());
        assert!(log.inbox().claim_splices(InboxTarget::NextStep).is_empty());
        assert!(log.inbox().has_pending());

        // A replay — a restart — rebuilds the hold along with the messages, so coming back up does
        // not quietly run what was stopped.
        let mut restored = EventLog::from_events(log.events());
        assert!(restored.inbox().held);
        assert!(restored.inbox().claim_splices(InboxTarget::NextTurn).is_empty());

        // Releasing is a log event too, and then the queued message goes (steering first).
        assert!(restored.append_inbox_hold(false).is_some());
        assert!(!restored.inbox().held);
        assert_eq!(restored.inbox().claim_splices(InboxTarget::NextTurn).len(), 2);
        // Recording the state the inbox is already in is not an event.
        assert!(restored.append_inbox_hold(false).is_none());
    }
}
