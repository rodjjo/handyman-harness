//! The session bridge: the durable state one live session is driven through, its inbox, goals and the question handshake.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// A `todo_write` snapshot the session refused.
///
/// The two failures are the spec's durable-log invariants: a write attempted outside an
/// open turn, and a snapshot that is malformed on its face (untrimmed/empty/duplicate
/// content). Both map onto the `todo_write` tool's error taxonomy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoInvariantError {
    /// A `todo/write` event was attempted while no turn was open (spec §5.2).
    OutsideTurn,
    /// The snapshot violates the log invariant (structure/trim/duplicates).
    Malformed(String),
}

impl std::fmt::Display for TodoInvariantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TodoInvariantError::OutsideTurn => write!(f, "todo/write appended outside any open turn"),
            TodoInvariantError::Malformed(detail) => write!(f, "malformed todo/write snapshot: {detail}"),
        }
    }
}

impl From<TodoInvariantError> for harness_todo_tools::TodoError {
    fn from(err: TodoInvariantError) -> Self {
        match err {
            TodoInvariantError::OutsideTurn => harness_todo_tools::TodoError::OutsideTurn,
            TodoInvariantError::Malformed(detail) => harness_todo_tools::TodoError::Session(detail),
        }
    }
}

/// The session is the `todo_write` tool's writer: the tool validates one list and hands
/// it here, and the engine appends the durable snapshot, updates the projection and
/// broadcasts it (enforcing the open-turn invariant on the way in).
impl harness_todo_tools::TodoWriter for SessionBridge {
    fn write_todos(
        &self,
        _caller: &harness_client::tools::CallerContext,
        todos: Vec<TodoItem>,
    ) -> Result<(), harness_todo_tools::TodoError> {
        SessionBridge::write_todos(self, todos).map(|_| ()).map_err(Into::into)
    }
}

/// The one shared handle to a single conversation.
///
/// It bundles an `Arc<Mutex<SessionEngine>>` holding the event-sourced runtime (the
/// log, meter, compaction, and context engines) and an optional `abort` sender that
/// asks the turn *currently being processed* in this session to stop. The
/// [`SessionEngine`] owns the broadcast channel too, so `record`/append fold the
/// visible row **and** broadcast through one locked step. One is created per live
/// session and a clone is handed to the router (and each websocket for that session).
#[derive(Clone)]
pub struct SessionBridge {
    engine: Arc<Mutex<SessionEngine>>,
    abort: Arc<Mutex<Option<mpsc::UnboundedSender<()>>>>,
    /// The single question this session's suspended turn is waiting on, if any.
    ///
    /// It lives here rather than in the engine because it is *live* handshake state,
    /// not log state: the suspended tool call owns one end of `tx`, the answer
    /// endpoint owns the other, and a restart simply drops it (the turn it belonged to
    /// is gone too). Never take the engine lock while holding this one.
    pending: Arc<Mutex<Option<PendingQuestion>>>,
    /// Whether the model may ask questions in this session (default: yes). The user's
    /// composer toggle flips it; the tool refuses with `QUESTIONS_DISABLED` when off.
    questions_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// This session's background jobs. It lives here (not in the engine) because a job
    /// is live process state, not log state: dropping the bridge tears the process trees
    /// down, and a restart starts with an empty registry.
    jobs: Arc<JobRegistry>,
    /// `listing` or `archived`, as the session's record has it.
    ///
    /// Live state for the same reason the jobs are: a save writes the session's own fields, and a
    /// live session used to write `listing` unconditionally — so archiving a session that then ran a
    /// turn silently un-archived it. The hub updates this whenever the API changes the record.
    visibility: Arc<Mutex<String>>,
    /// Completion notices not yet delivered to the agent (spec §4.5). The drive loop
    /// drains them into the transcript at the next step, so a busy agent sees them
    /// without polling, and the drive task opens a bounded follow-up turn when the agent
    /// went idle.
    notices: Arc<Mutex<Vec<String>>>,
    /// This session's turn queue, attached after the hub creates it. A settled job uses
    /// it to *wake* an idle drive task, which is otherwise blocked on its receiver: the
    /// notice alone would sit unread until the next user message.
    turns: Arc<Mutex<Option<mpsc::UnboundedSender<TurnRequest>>>>,
}

/// A question awaiting the user: what to render, and the channel that releases the
/// suspended `ask_user_question` call.
pub(crate) struct PendingQuestion {
    /// The harness-assigned correlation id for this pending question.
    question_id: String,
    /// The questions to render in the browser.
    questions: Vec<UserQuestion>,
    /// The suspended tool call's channel. `None` once it has been resolved, so a
    /// second resolution cannot double-send.
    tx: Option<oneshot::Sender<Result<Vec<UserAnswer>, UserQuestionError>>>,
}

/// Monotonic id source for pending questions (the browser echoes it back, so it
/// must not collide with a later question after a reconnect).
pub(crate) static QUESTION_ID_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_question_id() -> String {
    format!("question-{}", QUESTION_ID_SEQ.fetch_add(1, Ordering::Relaxed))
}

impl SessionBridge {
    /// Create a bridge over a runtime, with no turn queue attached.
    ///
    /// The session's background-job registry is created here, wired to this bridge: a
    /// started/settled job is broadcast to the session's websockets, and a settle also
    /// queues the agent-facing completion notice.
    pub fn new(engine: SessionEngine) -> Self {
        let engine = Arc::new(Mutex::new(engine));
        let notices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let turns: Arc<Mutex<Option<mpsc::UnboundedSender<TurnRequest>>>> = Arc::new(Mutex::new(None));
        let sink = {
            let engine = Arc::clone(&engine);
            let notices = Arc::clone(&notices);
            let turns = Arc::clone(&turns);
            Arc::new(move |event: JobEvent| match event {
                // A start and a live output refresh are the same UI update: upsert the job.
                JobEvent::Started(view) | JobEvent::Output(view) => {
                    engine.lock().expect("engine mutex poisoned").record(&SessionEvent::JobChange { job: view });
                }
                JobEvent::Settled { view, notice } => {
                    notices.lock().expect("notices mutex poisoned").push(notice.text());
                    // A **stopped** session is not woken by a job settling. The stop holds the
                    // inbox, and it also stops the session's screen — so an application the session
                    // started dies with the screen and *its* settle is the first thing to arrive
                    // afterwards. Waking on that would start the very turn the operator stopped and
                    // restart the screen the stop had just taken away (found live: `gnome-calculator`
                    // came straight back). The notice stays queued and goes out with the instruction
                    // that releases the hold; `deliver_job_notices` enforces the same rule, so a wake
                    // already in flight cannot sneak a turn past it either.
                    let stopped = engine.lock().expect("engine mutex poisoned").inbox_held();
                    engine.lock().expect("engine mutex poisoned").record(&SessionEvent::JobChange { job: view });
                    // Wake the drive task: if the session is idle it is blocked on its
                    // turn queue, so without this the notice would wait for the user.
                    if !stopped {
                        if let Some(turns) = turns.lock().expect("turns mutex poisoned").as_ref() {
                            let _ = turns.send(TurnRequest::Notice);
                        }
                    }
                }
            }) as harness_jobs::JobSink
        };
        SessionBridge {
            engine,
            abort: Arc::new(Mutex::new(None)),
            pending: Arc::new(Mutex::new(None)),
            questions_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            jobs: Arc::new(JobRegistry::new(SpillDir::resolve(), Some(sink))),
            visibility: Arc::new(Mutex::new(harness_database::VISIBILITY_LISTING.to_string())),
            notices,
            turns,
        }
    }

    /// Attach this session's turn queue, so a settled background job can wake the drive
    /// task (called by the hub when it registers the session live).
    pub fn attach_turns(&self, turns: mpsc::UnboundedSender<TurnRequest>) {
        *self.turns.lock().expect("turns mutex poisoned") = Some(turns);
    }

    // --- Background jobs (spec §4.5) -----------------------------------------

    /// This session's job registry — what the `bash` background path and the job tools
    /// resolve from the caller's session id.
    pub fn jobs(&self) -> Arc<JobRegistry> {
        Arc::clone(&self.jobs)
    }

    /// Take every pending completion notice (the drive loop injects them).
    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().expect("notices mutex poisoned"))
    }

    /// Whether a completion notice is waiting to be delivered.
    pub fn has_notices(&self) -> bool {
        !self.notices.lock().expect("notices mutex poisoned").is_empty()
    }

    /// Terminate this session's background process trees (session teardown). Called when
    /// a session is dropped from the hub, so deleting a workspace or a session never
    /// leaves a runaway job behind.
    pub fn shutdown_jobs(&self) {
        self.jobs.shutdown();
    }

    /// This session's uuid.
    pub fn id(&self) -> String {
        self.engine.lock().expect("engine mutex poisoned").id()
    }

    /// Record the last model this session was used with (set when the front end
    /// sends a message with a model override).
    pub fn set_model(&self, model: Option<String>) {
        self.engine.lock().expect("engine mutex poisoned").set_model(model);
    }

    /// The session's model; `None` means it has no route yet and cannot run.
    pub fn model(&self) -> Option<String> {
        self.engine.lock().expect("engine mutex poisoned").model()
    }

    /// Record the provider this session's model is served by.
    pub fn set_provider(&self, provider: Option<String>) {
        self.engine.lock().expect("engine mutex poisoned").set_provider(provider);
    }

    /// The session's provider; `None` means it has no route yet and cannot run.
    pub fn provider(&self) -> Option<String> {
        self.engine.lock().expect("engine mutex poisoned").provider()
    }

    /// Register the abort sender for the turn currently being processed.
    pub fn attach_abort(&self, tx: mpsc::UnboundedSender<()>) {
        *self.abort.lock().expect("abort mutex poisoned") = Some(tx);
    }

    /// Ask the turn currently being processed to stop, if any is in flight.
    ///
    /// A turn suspended on `ask_user_question` is *not* polling the abort channel —
    /// it is awaiting the user — so the pending question is resolved first (with
    /// `ASK_ABORTED`), which releases the tool call and lets the abort signal be
    /// observed by the drive loop as usual.
    pub fn request_stop(&self) {
        self.cancel_question(UserQuestionError::AskAborted);
        if let Some(tx) = self.abort.lock().expect("abort mutex poisoned").take() {
            let _ = tx.send(());
        }
    }

    /// A deep copy of the current conversation (for `/api/session`).
    ///
    /// Beyond the engine's view, the live handshake state is layered on: whether the
    /// user allows questions, and the question a suspended turn is waiting on (which
    /// is how a reconnecting browser re-renders it).
    pub fn snapshot(&self) -> Session {
        let mut session = self.engine.lock().expect("engine mutex poisoned").snapshot();
        session.questions_enabled = self.questions_enabled();
        session.pending_question = self.pending_question();
        session.jobs = self.jobs.views();
        session
    }

    /// Whether this session has a turn open — `snapshot().sending` without the deep copy.
    ///
    /// This is what the sidebar's running marks are made of, and it is asked for every session of
    /// every workspace on a poll, so it must not clone a conversation to answer.
    pub fn sending(&self) -> bool {
        self.engine.lock().expect("engine mutex poisoned").sending()
    }

    // --- The user-question handshake -----------------------------------------

    /// The pending question this session's turn is suspended on, if any.
    pub fn pending_question(&self) -> Option<PendingQuestionView> {
        self.pending
            .lock()
            .expect("pending mutex poisoned")
            .as_ref()
            .map(|pending| PendingQuestionView {
                question_id: pending.question_id.clone(),
                questions: pending.questions.clone(),
            })
    }

    /// Whether the model may ask the user a question in this session.
    pub fn questions_enabled(&self) -> bool {
        self.questions_enabled.load(Ordering::Relaxed)
    }

    /// Switch the "may the model ask questions?" toggle and broadcast it.
    pub fn set_questions_enabled(&self, enabled: bool) {
        self.questions_enabled.store(enabled, Ordering::Relaxed);
        self.emit(SessionEvent::UserQuestionsEnabled { enabled });
    }

    /// Resolve the pending question with the user's answers, returning its id.
    ///
    /// The answers are validated against the pending questions and normalized to one
    /// per question (see [`harness_user_question::validate_answers`]). An invalid
    /// batch leaves the question pending, so the user can correct it rather than
    /// losing the turn.
    pub fn resolve_question(&self, answers: Vec<UserAnswer>) -> Result<String, UserQuestionError> {
        let question_id = {
            let mut guard = self.pending.lock().expect("pending mutex poisoned");
            let pending = guard
                .as_mut()
                .ok_or_else(|| UserQuestionError::BadAnswers("no question is awaiting an answer".to_string()))?;
            let normalized = harness_user_question::validate_answers(&pending.questions, answers)?;
            let question_id = pending.question_id.clone();
            if let Some(tx) = pending.tx.take() {
                let _ = tx.send(Ok(normalized));
            }
            *guard = None;
            question_id
        };
        self.emit(SessionEvent::UserQuestionResolved { question_id: question_id.clone() });
        Ok(question_id)
    }

    /// Resolve the pending question with an error, if one is pending: the user's
    /// cancellation, a dialog dismissal, or a "Stop Generation".
    ///
    /// Idempotent — resolving nothing is a no-op — so the Stop path can call it
    /// unconditionally.
    pub fn cancel_question(&self, reason: UserQuestionError) {
        let question_id = {
            let mut guard = self.pending.lock().expect("pending mutex poisoned");
            match guard.take() {
                Some(mut pending) => {
                    if let Some(tx) = pending.tx.take() {
                        let _ = tx.send(Err(reason));
                    }
                    Some(pending.question_id)
                }
                None => None,
            }
        };
        if let Some(question_id) = question_id {
            self.emit(SessionEvent::UserQuestionResolved { question_id });
        }
    }

    /// The session is the `ask_user_question` tool's asker: the tool validates one
    /// batch, hands it here, and awaits the returned receiver while the turn stays
    /// suspended. Nothing is sent to the model server during the wait.
    fn open_question(&self, questions: Vec<UserQuestion>) -> Result<AnswerReceiver, UserQuestionError> {
        if !self.questions_enabled() {
            return Err(UserQuestionError::QuestionsDisabled);
        }
        // No browser, nobody to answer: fail fast instead of suspending a turn
        // forever (the spec's `NO_PROVIDER`). The count is the websocket subscribers.
        if self.engine.lock().expect("engine mutex poisoned").subscriber_count() == 0 {
            return Err(UserQuestionError::NoProvider);
        }
        let (tx, rx) = oneshot::channel();
        let question_id = next_question_id();
        {
            let mut guard = self.pending.lock().expect("pending mutex poisoned");
            if guard.is_some() {
                // Only one question may await the single user; a parallel second call
                // must not silently replace the first (the tool batch already carries
                // every question of this decision point).
                return Err(UserQuestionError::AlreadyPending);
            }
            *guard = Some(PendingQuestion {
                question_id: question_id.clone(),
                questions: questions.clone(),
                tx: Some(tx),
            });
        }
        self.emit(SessionEvent::UserQuestion { question_id, questions });
        Ok(rx)
    }

    /// The derived transcript the agent consumes (system prompt excluded).
    pub fn messages(&self) -> Vec<Message> {
        self.engine.lock().expect("engine mutex poisoned").resolve()
    }

    /// The raw event log (the append-only source of truth). Tests + tooling read
    /// it to assert the exact step/turn lifecycle the orchestrator drives.
    pub fn events(&self) -> Vec<harness_surface::Event> {
        self.engine.lock().expect("engine mutex poisoned").events().to_vec()
    }

    /// Append a user message to the log, fold its row, and broadcast it.
    pub fn append_user(&self, text: String) {
        self.engine.lock().expect("engine mutex poisoned").append_user(text);
    }

    /// Append a user message carrying attached images (vision input).
    pub fn append_user_with_images(&self, text: String, images: Vec<ImageAttachment>) {
        self.engine
            .lock()
            .expect("engine mutex poisoned")
            .append_user_with_images(text, images);
    }

    /// The session's pending inbox (steering and queued messages, in delivery order).
    pub fn inbox(&self) -> harness_surface::InboxState {
        self.engine.lock().expect("engine mutex poisoned").inbox()
    }

    /// Add one message to the session's pending inbox (queued or steering).
    pub fn inbox_append(&self, target: harness_surface::InboxTarget, message: harness_surface::PendingMessage) {
        self.engine.lock().expect("engine mutex poisoned").inbox_append(target, message);
    }

    /// Replace one pending message in place. Returns whether it was pending.
    pub fn inbox_replace(&self, id: &str, message: harness_surface::PendingMessage) -> bool {
        self.engine.lock().expect("engine mutex poisoned").inbox_replace(id, message)
    }

    /// Remove one pending message. Returns whether it was pending.
    pub fn inbox_remove(&self, id: &str) -> bool {
        self.engine.lock().expect("engine mutex poisoned").inbox_remove(id)
    }

    /// Move one queued prompt onto the running turn's steering list. Returns whether it was queued.
    pub fn inbox_steer(&self, id: &str) -> bool {
        self.engine.lock().expect("engine mutex poisoned").inbox_steer(id)
    }

    /// Discard every pending message.
    pub fn inbox_clear(&self) {
        self.engine.lock().expect("engine mutex poisoned").inbox_clear();
    }

    /// Claim the batch for one boundary, removing it from the durable inbox.
    pub fn inbox_claim(&self, target: harness_surface::InboxTarget) -> Vec<harness_surface::PendingMessage> {
        self.engine.lock().expect("engine mutex poisoned").inbox_claim(target)
    }

    /// Move every steering message onto the queued list (see `SessionEngine::demote_steering`).
    pub fn demote_steering(&self) {
        self.engine.lock().expect("engine mutex poisoned").demote_steering();
    }

    /// Hold the pending inbox (a stop): nothing pending is claimed, and a settling job does not wake
    /// the session either, until the hold is released.
    pub fn hold_inbox(&self) {
        self.engine.lock().expect("engine mutex poisoned").hold_inbox();
    }

    /// Release the pending inbox (the operator asked for work). Returns whether it was held.
    pub fn release_inbox(&self) -> bool {
        self.engine.lock().expect("engine mutex poisoned").release_inbox()
    }

    /// Whether a stop is holding the pending inbox.
    pub fn inbox_held(&self) -> bool {
        self.engine.lock().expect("engine mutex poisoned").inbox_held()
    }

    /// Append an assistant node (content/tool calls) and finalize or continue the turn.
    pub fn append_assistant(&self, content: Option<String>, tool_calls: Option<Vec<ToolCall>>) {
        self.engine.lock().expect("engine mutex poisoned").append_assistant(content, tool_calls);
    }

    /// Append a tool execution result to the log, fold its row, and broadcast it.
    pub fn append_tool_result(&self, call_id: String, content: String) {
        self.engine.lock().expect("engine mutex poisoned").append_tool_result(call_id, content);
    }

    /// Append a tool result with the tool's **presentation metadata** (the applied diff of an
    /// `edit`, say): logged so a restart replays it, folded onto the row, and broadcast. The
    /// model-facing content is unchanged.
    pub fn append_tool_result_with_meta(&self, call_id: String, content: String, meta: Option<serde_json::Value>) {
        self.engine
            .lock()
            .expect("engine mutex poisoned")
            .append_tool_result_with_meta(call_id, content, meta);
    }

    /// Append a transcript message to the durable log (used by the orchestrator
    /// after each agent round). This persists the message for the next request but
    /// does **not** fold a visible row or broadcast it — the visible row is folded
    /// separately via [`SessionBridge::record`]. Never blocks; the lock is released
    /// immediately.
    pub fn append_message(&self, message: Message) {
        self.engine.lock().expect("engine mutex poisoned").append_message(message);
    }

    /// Begin a turn (broadcasts `TurnStart`).
    pub fn append_turn_start(&self) {
        self.engine.lock().expect("engine mutex poisoned").append_turn_start();
    }

    /// Begin a step (broadcasts `StepStart`).
    pub fn append_step_start(&self) {
        self.engine.lock().expect("engine mutex poisoned").append_step_start();
    }

    /// Project dynamic runtime telemetry onto the surface, injecting a user message
    /// when the telemetry changed. Returns whether a message was injected.
    pub fn project_dynamic(&self, current: Option<String>) -> bool {
        self.engine.lock().expect("engine mutex poisoned").project_dynamic(current)
    }

    /// Anchor the current step boundary with the engine's clock, injecting the
    /// temporal user message when the configured interval elapsed. Returns whether
    /// a message was injected.
    pub fn anchor_step(&self) -> bool {
        self.engine.lock().expect("engine mutex poisoned").anchor_step()
    }

    /// Inject the durable workspace-instruction baseline when it is missing from
    /// the surface or was recorded under a different policy. Returns whether a
    /// message was appended (a no-op keeps the KV-cache prefix intact).
    pub fn ensure_instruction_baseline(&self) -> bool {
        self.engine.lock().expect("engine mutex poisoned").ensure_instruction_baseline()
    }

    /// Record a path the agent's file tools (`read`/`write`/`edit`) touched. The
    /// next step's [`SessionBridge::reconcile_instructions`] probes the directories
    /// between the working directory and that path.
    pub fn note_touched_file(&self, path: impl Into<String>) {
        self.engine.lock().expect("engine mutex poisoned").note_touched_file(path.into());
    }

    /// Append the workspace-instruction delta for the touched files, if any.
    pub fn reconcile_instructions(&self) -> bool {
        self.engine.lock().expect("engine mutex poisoned").reconcile_instructions()
    }

    /// The session's instruction baseline identity, when instructions are loaded.
    pub fn instruction_identity(&self) -> Option<String> {
        self.engine.lock().expect("engine mutex poisoned").instruction_identity().map(str::to_string)
    }

    /// How many instruction files the session currently has loaded.
    pub fn tracked_instructions(&self) -> usize {
        self.engine.lock().expect("engine mutex poisoned").tracked_instructions()
    }

    /// End the current turn as finished, stopped, errored, or blocked.
    pub fn append_turn_finished(&self) {
        self.engine.lock().expect("engine mutex poisoned").append_turn_end(harness_surface::TurnEndReason::Completed);
    }
    pub fn append_turn_stopped(&self) {
        self.engine.lock().expect("engine mutex poisoned").append_turn_end(harness_surface::TurnEndReason::Aborted);
    }
    pub fn append_turn_errored(&self) {
        self.engine.lock().expect("engine mutex poisoned").append_turn_end(harness_surface::TurnEndReason::Blocked);
    }

    /// Persist any goal-state change since the last call as `GoalChange` events and
    /// broadcast them, so the UI renders goal metadata without polling. The
    /// orchestrator calls this after each round (and after tool dispatch).
    pub fn persist_goals(&self) {
        self.engine.lock().expect("engine mutex poisoned").persist_goals();
    }

    /// Append a goal continuation prompt as a conversation node (folds a visible row
    /// and broadcasts), carrying the goal attribution (`goal:{id}@{revision}`).
    pub fn append_attributed_goal_message(&self, msg: AttributedGoalMessage) {
        self.engine.lock().expect("engine mutex poisoned").append_attributed_goal_message(msg);
    }

    /// One older page of the conversation, ending just before `before_seq` (see
    /// [`SessionEngine::page_before`]).
    pub fn page_before(&self, before_seq: SeqNo, max_rows: usize) -> Option<Page> {
        self.engine.lock().expect("engine mutex poisoned").page_before(before_seq, max_rows)
    }

    /// The session's autonomous goals, oldest-first (for the frontend snapshot).
    pub fn goals(&self) -> Vec<GoalView> {
        self.engine.lock().expect("engine mutex poisoned").goals()
    }

    /// Create an autonomous goal with the given objective and round cap, persisting the
    /// creation `GoalChange` and broadcasting it. Returns the created snapshot. The goal
    /// starts Armed so the driver can drive it; a restored or forked session instead
    /// loads its goals Disarmed (see [`SessionEngine::restore`]).
    pub fn create_goal(&self, objective: impl Into<String>, max_goal_rounds: u64) -> GoalSnapshot {
        self.engine.lock().expect("engine mutex poisoned").create_goal(objective, max_goal_rounds)
    }

    /// A shared handle to this session's [`GoalSystem`]. Cloning is cheap (Arc-backed)
    /// and lets a goal tool resolve the exact goal registry backing this session so a
    /// per-session tool call reaches the right session's goals (not another's).
    pub fn goals_system(&self) -> GoalSystem {
        self.engine.lock().expect("engine mutex poisoned").goals_system()
    }

    /// Pause this session's Active goals (see [`SessionEngine::pause_active_goals`]).
    pub fn pause_active_goals(&self, reason: &str) -> usize {
        self.engine.lock().expect("engine mutex poisoned").pause_active_goals(reason)
    }

    /// Fold a live/ephemeral event into the visible rows **and** broadcast it.
    pub fn record(&self, event: SessionEvent) {
        self.engine.lock().expect("engine mutex poisoned").record(&event);
    }

    /// Persist one contiguous thinking phase to the durable log (log metadata). The
    /// live row is folded separately by [`SessionBridge::record`]; this is what lets a
    /// restored session re-render the reasoning it streamed.
    pub fn append_thinking(&self, text: String) {
        self.engine.lock().expect("engine mutex poisoned").append_thinking(text);
    }

    /// Observe an in-flight request's usage (Anchor-and-Delta anchor point).
    pub fn observe_usage(&self, usage: Option<&harness_client::api::Usage>) {
        self.engine.lock().expect("engine mutex poisoned").observe_usage(usage);
    }

    /// Fold the in-flight usage into the cumulative projection (once per response).
    pub fn commit_usage(&self) {
        self.engine.lock().expect("engine mutex poisoned").commit_usage();
    }

    /// Rename this session: the name a snapshot reports and every later save writes back.
    pub fn rename(&self, name: &str) {
        self.engine.lock().expect("engine mutex poisoned").rename(name);
    }

    /// Record the session's visibility (`listing` / `archived`), as its file now has it.
    pub fn set_visibility(&self, visibility: &str) {
        *self.visibility.lock().expect("visibility mutex poisoned") = visibility.to_string();
    }

    /// The visibility a save writes: whatever the session's record was last set to.
    pub fn visibility(&self) -> String {
        self.visibility.lock().expect("visibility mutex poisoned").clone()
    }

    /// Set the context window this session's pressure is measured against (the
    /// per-model window the orchestrator resolved for the current turn).
    pub fn set_context_window(&self, window: u64) {
        self.engine.lock().expect("engine mutex poisoned").set_context_window(window);
    }

    /// The current instant, from this session's clock (see
    /// [`SessionEngine::now_utc`]). The system prompt's date line is composed from it.
    pub fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        self.engine.lock().expect("engine mutex poisoned").now_utc()
    }

    /// Apply the deployment's current system prompt to this session, so the request it is
    /// about to send, the occupancy it reports and the envelope it records all agree.
    pub fn set_system_prompt(&self, prompt: String) {
        self.engine.lock().expect("engine mutex poisoned").set_system_prompt(prompt);
    }

    /// The id of the workspace this session belongs to.
    ///
    /// Cheap on purpose (the engine's seed), unlike [`SessionBridge::snapshot`]: the skills
    /// tools resolve it on every call, and the prompt composer on every turn.
    pub fn workspace_id(&self) -> String {
        self.engine.lock().expect("engine mutex poisoned").seed.workspace.clone()
    }

    /// The agent's current task list (the `todos` projection).
    pub fn todos(&self) -> Vec<TodoItem> {
        self.engine.lock().expect("engine mutex poisoned").todos().to_vec()
    }

    /// Replace this session's task list with one `todo_write` snapshot: append the
    /// durable event, update the projection and broadcast it. Fails when the session
    /// has no open turn, so a stray write cannot land outside a turn.
    pub fn write_todos(&self, todos: Vec<TodoItem>) -> Result<usize, TodoInvariantError> {
        self.engine.lock().expect("engine mutex poisoned").write_todos(todos)
    }

    /// Emit a live event to every connected websocket for this session.
    pub fn emit(&self, event: SessionEvent) {
        self.engine.lock().expect("engine mutex poisoned").record(&event);
    }

    /// Subscribe a new websocket connection to this session's event stream.
    pub fn events_rx(&self) -> broadcast::Receiver<SessionEvent> {
        self.engine.lock().expect("engine mutex poisoned").events_rx()
    }

    /// Begin a compression pass and hand back its Stage-2 plan, if the context is over pressure.
    ///
    /// The lock is taken only for the planning. The caller makes the summarization call with the
    /// engine unlocked (see [`SessionBridge::finish_compaction`]), which is what keeps the HTTP
    /// API — and the browser — responsive while a slow model writes the checkpoint.
    pub fn begin_compaction(&self) -> Result<Option<CompactionPlan>, harness_compaction::CompactionError> {
        let mut engine = self.engine.lock().expect("engine mutex poisoned");
        let turn = engine.turn();
        engine.begin_compaction(turn)
    }

    /// [`SessionBridge::begin_compaction`] ignoring the pressure trigger.
    ///
    /// The drive loop uses this to recover from a provider that rejected the request as too large:
    /// the provider's refusal, not the harness's estimate, is the signal to squeeze the context.
    pub fn begin_compaction_forced(&self) -> Result<Option<CompactionPlan>, harness_compaction::CompactionError> {
        let mut engine = self.engine.lock().expect("engine mutex poisoned");
        let turn = engine.turn();
        engine.begin_compaction_forced(turn)
    }

    /// The compaction policy's provider-overflow retry budget for one turn. The drive loop reads it
    /// up front and counts against it as it retries.
    pub fn max_overflow_retries(&self) -> u32 {
        self.engine.lock().expect("engine mutex poisoned").max_overflow_retries()
    }

    /// Replace the tool schemas the session prices, so the meter sees the registry as it stands
    /// (MCP tools can be published or withdrawn after an engine is built).
    pub fn set_tool_schemas(&self, tool_schemas: String) {
        self.engine.lock().expect("engine mutex poisoned").set_tool_schemas(tool_schemas);
    }

    /// Commit a prepared plan's summary.
    pub fn finish_compaction(&self, plan: CompactionPlan, summarization: harness_compaction::Summarization) -> Result<(), harness_compaction::CompactionError> {
        self.engine
            .lock()
            .expect("engine mutex poisoned")
            .finish_compaction(plan, summarization)
    }

    /// Note a fragment of the checkpoint the summarizer is writing (the drive loop streams the
    /// call with this engine unlocked, so it takes the lock only for the length of one fragment).
    pub fn note_compaction_progress(&self, text: &str) {
        self.engine.lock().expect("engine mutex poisoned").note_compaction_progress(text);
    }

    /// Note a fragment of the summarizer's reasoning about the checkpoint.
    pub fn note_compaction_thinking(&self, text: &str) {
        self.engine.lock().expect("engine mutex poisoned").note_compaction_thinking(text);
    }

    /// Abandon a prepared plan (the model call failed, or the turn was stopped).
    pub fn abort_compaction(&self, plan: CompactionPlan, reason: &str) {
        self.engine.lock().expect("engine mutex poisoned").abort_compaction(plan, reason);
    }

    /// The current context occupancy snapshot.
    pub fn occupancy(&self) -> Occupancy {
        self.engine.lock().expect("engine mutex poisoned").occupancy()
    }

    /// The on-disk [`harness_database::Session`] shape for this conversation.
    ///
    /// `events` (the append-only log) is the source of truth and survives a restart;
    /// `messages` is the derived transcript kept for API/UI + legacy compat. `rows`
    /// are not stored (they are the live streaming view). The visibility is the live session's own
    /// (see [`SessionBridge::set_visibility`]), so archiving a running session's record is not undone
    /// by the next turn it saves.
    pub fn persist(&self) -> harness_database::Session {
        let engine = self.engine.lock().expect("engine mutex poisoned");
        harness_database::Session {
            workspace: engine.seed.workspace.clone(),
            id: engine.seed.id.clone(),
            name: engine.seed.name.clone(),
            model: engine.seed.model.clone(),
            provider: engine.seed.provider.clone(),
            created: engine.seed.created.clone(),
            messages: engine.resolve(),
            events: engine.events().to_vec(),
            visibility: self.visibility(),
        }
    }
}

/// The session is the `ask_user_question` tool's asker. The tool (in
/// `harness-user-question`) validates the batch and enforces caller authority; this
/// impl only owns the live handshake — pending slot, browser broadcast, and the
/// channel the suspended turn waits on.
impl UserQuestionAsker for SessionBridge {
    fn ask(
        &self,
        _caller: &harness_client::tools::CallerContext,
        questions: Vec<UserQuestion>,
    ) -> Result<AnswerReceiver, UserQuestionError> {
        self.open_question(questions)
    }
}

impl Default for SessionBridge {
    fn default() -> Self {
        // A stub summarizer keeps the default bridge usable in tests without a client.
        let engine = SessionEngine::new(
            EngineSeed {
                id: "default".to_string(),
                workspace: "default".to_string(),
                name: "default".to_string(),
                model: None,
                provider: None,
                created: harness_database::today(),
                workspace_root: None,
            },
            Box::new(engine::StubSummarizer),
            EngineConfig {
                system_prompt: String::new(),
                context_window: 0,
                tz_offset_secs: 0,
                compaction_policy: harness_compaction::CompactionPolicy::default(),
                instructions: harness_context::InstructionsConfig::default().without_user_home(),
            },
            String::new(),
            broadcast::channel(1).0,
        );
        SessionBridge::new(engine)
    }
}
