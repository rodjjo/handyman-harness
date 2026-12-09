//! Goals, background jobs and the user-question handshake: the collaboration surface.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// A `(code, detail)` blocker reason for `block` transitions.
#[derive(Debug, Deserialize)]
pub(crate) struct BlockerSpec {
    /// The machine-readable blocker code (e.g. `blocked_too_soon`).
    #[serde(default)]
    pub code: String,
    /// The human-readable blocker detail.
    #[serde(default)]
    pub detail: String,
}

/// The body of `POST /api/goals` (create a goal for a session).
#[derive(Debug, Deserialize)]
pub(crate) struct GoalCreateRequest {
    /// The session the goal belongs to.
    pub session_id: String,
    /// The goal objective.
    pub objective: String,
    /// The autonomous-round cap (0 = unlimited).
    #[serde(default)]
    pub max_goal_rounds: Option<u64>,
    /// The provider this goal is to run on, when the caller hands one over (the composer's pick).
    #[serde(default)]
    pub provider: Option<String>,
    /// The model this goal is to run on, alongside `provider`.
    #[serde(default)]
    pub model: Option<String>,
}

/// The body of `POST /api/goals/{id}/transition` (spec §12.1).
#[derive(Debug, Deserialize)]
pub(crate) struct GoalTransitionRequest {
    /// The session the goal belongs to.
    pub session_id: String,
    /// The transition to request (`pause`, `resume`, `complete`, `edit`, `block`, `clear`).
    pub action: String,
    /// The revision the caller read the goal at (for CAS conflict detection). Optional:
    /// defaults to the current revision.
    #[serde(default)]
    pub revision: Option<u32>,
    /// For `edit`: the new objective.
    #[serde(default)]
    pub objective: Option<String>,
    /// For `block`: the `(code, detail)` blocker reason.
    #[serde(default)]
    pub blocker: Option<BlockerSpec>,
    /// For `resume`: the provider the goal is to run on. A goal is *work*, so the route arrives with
    /// it exactly as it does with a message — a session that has never been sent one has no route on
    /// the server, and a goal activated without one can only sit Active.
    #[serde(default)]
    pub provider: Option<String>,
    /// For `resume`: the model the goal is to run on, alongside `provider`.
    #[serde(default)]
    pub model: Option<String>,
}

/// The body of `DELETE /api/goals/{id}` (soft-delete).
#[derive(Debug, Deserialize)]
pub(crate) struct GoalDeleteRequest {
    /// The session the goal belongs to.
    pub session_id: String,
}

/// The body of `POST /api/goals/bulk` — one lifecycle action applied to **every** live
/// goal of a session (the front end's "Resume all" / "Pause all" / "Remove all").
#[derive(Debug, Deserialize)]
pub(crate) struct GoalBulkRequest {
    /// The session whose goals are acted on.
    pub session_id: String,
    /// The action to apply to every live goal: `resume`, `pause`, or `clear`.
    pub action: String,
    /// For `resume`: the provider the resumed goals are to run on (see [`GoalTransitionRequest`]).
    #[serde(default)]
    pub provider: Option<String>,
    /// For `resume`: the model the resumed goals are to run on, alongside `provider`.
    #[serde(default)]
    pub model: Option<String>,
}

/// The body of `POST /api/sessions/{id}/user-question/answer`.
#[derive(Debug, Deserialize)]
pub(crate) struct UserQuestionAnswerRequest {
    /// The user's answers. A question left out is recorded as skipped, so the tool
    /// result always answers every question.
    #[serde(default)]
    pub answers: Vec<UserAnswer>,
}

/// The body of `POST /api/sessions/{id}/user-question/enabled`.
#[derive(Debug, Deserialize)]
pub(crate) struct UserQuestionsEnabledRequest {
    /// Whether the model may ask the user questions in this session.
    pub enabled: bool,
}

/// `POST /api/sessions/{id}/user-question/answer` — resolve the pending
/// `ask_user_question` with the user's answers, releasing the suspended turn.
///
/// `400` when the batch does not match the pending questions (the question stays
/// pending, so the user can correct it), `409` when nothing is pending, `404` for
/// an unknown session.
pub(crate) async fn api_answer_user_question(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    Json(req): Json<UserQuestionAnswerRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let id = params.0.0;
    let bridge = hub
        .get_bridge(&id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("unknown session '{id}'")))?;
    if bridge.pending_question().is_none() {
        return Err(api_error(StatusCode::CONFLICT, "no question is awaiting an answer"));
    }
    match bridge.resolve_question(req.answers) {
        Ok(question_id) => Ok(Json(serde_json::json!({
            "status": "ok",
            "session_id": id,
            "question_id": question_id,
        }))),
        Err(err) => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "status": "error", "code": err.code(), "error": err.message() })),
        )),
    }
}

/// `POST /api/sessions/{id}/user-question/cancel` — the user dismissed the prompt
/// ("Chat about it" / the Abort button): the tool call fails with `ASK_CANCELLED`
/// and the composer returns so they can type free-form feedback. Idempotent.
pub(crate) async fn api_cancel_user_question(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let id = params.0.0;
    let bridge = hub
        .get_bridge(&id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("unknown session '{id}'")))?;
    bridge.cancel_question(UserQuestionError::AskCancelled);
    Ok(Json(serde_json::json!({ "status": "ok", "session_id": id })))
}

/// `POST /api/sessions/{id}/user-question/enabled` — switch whether the model may
/// ask questions at all (the composer's toggle for when the user steps away).
pub(crate) async fn api_set_user_questions_enabled(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String,)>,
    Json(req): Json<UserQuestionsEnabledRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let id = params.0.0;
    let bridge = hub
        .get_bridge(&id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("unknown session '{id}'")))?;
    bridge.set_questions_enabled(req.enabled);
    Ok(Json(serde_json::json!({
        "status": "ok",
        "session_id": id,
        "questions_enabled": bridge.questions_enabled(),
    })))
}

/// `POST /api/sessions/{id}/jobs/{job_id}/kill` — stop one of a session's background
/// jobs from the browser (the same cancellation `job_kill` performs for the model).
/// `404` for an unknown session or job.
pub(crate) async fn api_kill_job(
    State(hub): State<SessionHub>,
    params: axum::extract::Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (id, job_id) = (params.0.0, params.0.1);
    let bridge = hub
        .get_bridge(&id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("unknown session '{id}'")))?;
    match bridge.jobs().kill(&job_id, "stopped from the browser") {
        Ok(outcome) => Ok(Json(serde_json::json!({
            "status": "ok",
            "session_id": id,
            "job_id": job_id,
            "outcome": format!("{outcome:?}"),
        }))),
        Err(err) => Err(api_error(StatusCode::NOT_FOUND, err.to_string())),
    }
}

/// `GET /api/goals?session_id=…` — the session's autonomous goals, oldest-first.
pub(crate) async fn api_list_goals(State(hub): State<SessionHub>, uri: Uri) -> Json<Vec<harness_goals::GoalView>> {
    let id = query_param(&uri, "session_id").unwrap_or_default();
    Json(hub.get_bridge(&id).map(|bridge| bridge.goals()).unwrap_or_default())
}

/// `POST /api/goals` — create a goal for a session (spec §12.1). Returns the created
/// snapshot, or `404` for an unknown session.
pub(crate) async fn api_create_goal(State(hub): State<SessionHub>, Json(req): Json<GoalCreateRequest>) -> Result<Json<harness_goals::GoalSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    let rounds = req.max_goal_rounds.unwrap_or(0);
    match hub.get_bridge(&req.session_id) {
        Some(bridge) => {
            // The route the goal was created with is the session's from here on, so a goal added
            // first and resumed later needs no second hand-over (see `adopt_route`).
            if let Err(err) = hub.adopt_route(&req.session_id, req.provider.as_deref(), req.model.as_deref()) {
                harness_log::warn("harness-httpd", format!("goal created without adopting its route: {err}"));
            }
            // A user-added goal starts Paused, so there is nothing to drive yet: it wakes
            // the session when the user resumes it (a `resume` transition enqueues a goal
            // drive). An agent-created goal starts Active and drives immediately.
            let snapshot = bridge.create_goal(req.objective.clone(), rounds);
            // The goal is a log event: without saving the session it would only exist in memory
            // and a restart would drop it.
            if let Err(err) = hub.persist_goals(&req.session_id) {
                harness_log::warn("harness-httpd", format!("goal created but not persisted: {err}"));
            }
            Ok(Json(snapshot))
        }
        None => Err(not_found_body(&format!("session '{}'", req.session_id))),
    }
}

/// Whether this session can run a round at all: a provider **and** a model, and a provider the
/// deployment still declares. This is the same question the drive task asks before it starts a turn
/// (`session_client` in `harness-core`), asked *before* a goal is activated rather than after.
fn goal_route_ready(hub: &SessionHub, session_id: &str) -> bool {
    match hub.session_route(session_id) {
        Some((Some(provider), Some(model))) => {
            !provider.is_empty() && !model.is_empty() && hub.provider_pool().client_for(&provider).is_some()
        }
        _ => false,
    }
}

/// The refusal for activating a goal this session has no model to run.
///
/// The harness keeps no default model (`docs/running.md`), so the operator's pick is the only route
/// there is, and saying which one is missing is the difference between a goal that sits Active with
/// nothing running and one they can start.
fn no_goal_route_response() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "status": "error",
            "code": "no_model_route",
            "detail": "this session has no provider and model to run a turn on: pick one in the composer's Model menu, then resume the goal (the harness keeps no default model)",
        })),
    )
}

/// `POST /api/goals/{id}/transition` — run one transition against a goal (spec §12.1).
///
/// The goal id is the path segment; `session_id`, `action`, and an optional `revision`
/// (defaulting to the current revision for CAS) come from the body. Mutating the shared
/// goal registry via the bridge's `GoalSystem`, then persisting + broadcasting the
/// resulting `GoalChange` so the UI updates without polling.
///
/// A `resume` carries the (`provider`, `model`) it is to run on, and is refused with `409` when the
/// session still has no route: an Active goal whose session has no model can only sit there.
pub(crate) async fn api_transition_goal(State(hub): State<SessionHub>, Path(goal_id): Path<String>, Json(req): Json<GoalTransitionRequest>) -> Result<Json<harness_goals::GoalSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    let bridge = hub.get_bridge(&req.session_id).ok_or_else(|| not_found_body(&format!("session '{}'", req.session_id)))?;
    if req.action == "resume" {
        // The route travels with the resume, exactly as it does with a message…
        hub.adopt_route(&req.session_id, req.provider.as_deref(), req.model.as_deref())
            .map_err(|err| (StatusCode::NOT_FOUND, Json(serde_json::json!({ "status": "error", "error": err }))))?;
        // …and a goal with no model to run on is refused *before* it is activated, leaving it Paused
        // (the state the operator can act on) instead of Active-and-undriven.
        if !goal_route_ready(&hub, &req.session_id) {
            return Err(no_goal_route_response());
        }
    }
    let system = bridge.goals_system();
    let current = system.get(&goal_id).ok_or_else(|| not_found_body(&goal_id))?;
    let command = build_goal_command(&req.action, goal_id, req.revision.unwrap_or(current.revision), req.objective, req.blocker).map_err(goal_error_response)?;
    let (snapshot, _event) = system.set_goal(command).map_err(goal_error_response)?;
    // Activating a **user-created** goal (re)asserts the user's priority: any goal the
    // agent created is removed so it cannot compete with the user's active goal. (The
    // create path purges too; this closes the window where the agent created a goal
    // while the user's goal sat Paused.)
    if req.action == "resume" && snapshot.origin == harness_surface::GoalOrigin::User {
        let cleared = system.clear_agent_goals();
        if !cleared.is_empty() {
            harness_log::info(
                "harness-httpd",
                format!("user goal resumed; removed {} agent-created goal(s): {cleared:?}", cleared.len()),
            );
        }
    }
    if let Err(err) = hub.persist_goals(&req.session_id) {
        harness_log::warn("harness-httpd", format!("goal transition not persisted: {err}"));
    }
    // Resuming re-arms a goal: wake the drive task so the agent picks the work back
    // up immediately, exactly like creating one.
    if req.action == "resume" {
        let _ = hub.enqueue_goal_drive(&req.session_id);
    }
    Ok(Json(snapshot))
}

/// `POST /api/goals/bulk` — apply one lifecycle action to **every** live goal of a
/// session (the front end's "Resume all" / "Pause all" / "Remove all", each confirmed
/// in the UI).
///
/// `resume` activates every non-Active goal (Paused or Blocked) and wakes the session's
/// drive task once; `pause` stops every Active goal; `clear` soft-deletes every live
/// goal. Each mutation persists + broadcasts its own `GoalChange`, so the UI updates
/// without polling. A goal already in the target state is a no-op (so a bulk resume of
/// one already-Active goal only refreshes the drive). Returns the session's remaining
/// live goals.
pub(crate) async fn api_bulk_goals(State(hub): State<SessionHub>, Json(req): Json<GoalBulkRequest>) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !matches!(req.action.as_str(), "pause" | "resume" | "clear") {
        return Err(goal_error_response(harness_goals::GoalError::InvalidBlocker {
            reason: format!("unknown bulk action '{}'; expected pause, resume or clear", req.action),
        }));
    }
    let bridge = hub.get_bridge(&req.session_id).ok_or_else(|| not_found_body(&format!("session '{}'", req.session_id)))?;
    let system = bridge.goals_system();
    if req.action == "resume" {
        // The route travels with the batch, exactly as it does with a single resume…
        hub.adopt_route(&req.session_id, req.provider.as_deref(), req.model.as_deref())
            .map_err(|err| (StatusCode::NOT_FOUND, Json(serde_json::json!({ "status": "error", "error": err }))))?;
        // …and the batch is refused only when it would **activate** something: a resume whose goals
        // are all already Active runs no round, so it is not refused for a route it does not need.
        let would_activate = system
            .get_goals()
            .into_iter()
            .any(|g| g.phase != harness_surface::GoalPhase::Complete && g.phase != harness_surface::GoalPhase::Active);
        if would_activate && !goal_route_ready(&hub, &req.session_id) {
            return Err(no_goal_route_response());
        }
    }
    let mut changed = 0usize;
    // A snapshot of the live goals: `get_goals` includes finished (Complete) goals for
    // the persistence diff, so they are filtered out here.
    for goal in system.get_goals().into_iter().filter(|g| g.phase != harness_surface::GoalPhase::Complete) {
        let applied = match req.action.as_str() {
            "pause" if goal.phase == harness_surface::GoalPhase::Active => system.pause(&goal.goal_id, goal.revision).map(|_| true),
            "pause" => Ok(false),
            "resume" if goal.phase != harness_surface::GoalPhase::Active => system.resume(&goal.goal_id, goal.revision).map(|_| true),
            "resume" => Ok(false),
            // `clear` on a live goal; a soft-delete that keeps the log's audit trail.
            _ => system.clear(&goal.goal_id, goal.revision).map(|_| true),
        };
        match applied {
            Ok(true) => changed += 1,
            Ok(false) => {}
            // A goal that changed under us (a CAS conflict) is skipped rather than
            // aborting the whole batch.
            Err(err) => harness_log::warn(
                "harness-httpd",
                format!("bulk {} skipped goal {}: {err}", req.action, goal.goal_id),
            ),
        }
    }
    if let Err(err) = hub.persist_goals(&req.session_id) {
        harness_log::warn("harness-httpd", format!("bulk goal action not persisted: {err}"));
    }
    // Resuming re-arms goals: one wake-up drives whatever is now drivable.
    if req.action == "resume" {
        let _ = hub.enqueue_goal_drive(&req.session_id);
    }
    let goals = hub.get_bridge(&req.session_id).map(|b| b.goals()).unwrap_or_default();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "action": req.action,
        "changed": changed,
        "goals": goals,
    })))
}

/// `DELETE /api/goals/{id}` — remove a goal from the session (spec §12.1).
///
/// The goal is cleared (recorded as finished in the event log, so replay stays
/// deterministic) and therefore disappears from every exposed view. Returns the
/// session's remaining live goals on success, or `404` for an unknown session/goal.
pub(crate) async fn api_delete_goal(State(hub): State<SessionHub>, Path(goal_id): Path<String>, Json(req): Json<GoalDeleteRequest>) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let bridge = hub.get_bridge(&req.session_id).ok_or_else(|| not_found_body(&format!("session '{}'", req.session_id)))?;
    let system = bridge.goals_system();
    let current = system.get(&goal_id).ok_or_else(|| not_found_body(&goal_id))?;
    system.clear(&goal_id, current.revision).map_err(goal_error_response)?;
    if let Err(err) = hub.persist_goals(&req.session_id) {
        harness_log::warn("harness-httpd", format!("goal delete not persisted: {err}"));
    }
    let goals = hub.get_bridge(&req.session_id).map(|bridge| bridge.goals()).unwrap_or_default();
    Ok(Json(serde_json::json!({ "status": "deleted", "goal_id": goal_id, "goals": goals })))
}

/// Map a [`harness_goals::GoalError`] to an appropriate `4xx` status. `NotFound` /
/// `NotFoundByRevision` and the CAS / drive / blocker-resistance conflicts are `409`
/// and `404` respectively; everything else is a `400` bad request.
pub(crate) fn goal_error_response(err: harness_goals::GoalError) -> (StatusCode, Json<serde_json::Value>) {
    let status = match err {
        harness_goals::GoalError::NotFound { .. } => StatusCode::NOT_FOUND,
        harness_goals::GoalError::NotFoundByRevision { .. } | harness_goals::GoalError::Conflict { .. } | harness_goals::GoalError::DriveInProgress { .. } | harness_goals::GoalError::BlockedTooSoon { .. } => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(serde_json::json!({ "status": "error", "code": err.code(), "detail": err.message() })))
}

/// Build the [`harness_goals::GoalCommand`] for a transition request, validating that
/// the `edit`/`block` verbs carry their required payload. An unknown action surfaces as
/// a `400` (`InvalidBlocker`) rather than a `panic`.
pub(crate) fn build_goal_command(action: &str, goal_id: String, revision: u32, objective: Option<String>, blocker: Option<BlockerSpec>) -> Result<harness_goals::GoalCommand, harness_goals::GoalError> {
    match action {
        "pause" => Ok(harness_goals::GoalCommand::Pause { goal_id, revision }),
        "resume" => Ok(harness_goals::GoalCommand::Resume { goal_id, revision }),
        "complete" => Ok(harness_goals::GoalCommand::Complete { goal_id, revision }),
        "clear" => Ok(harness_goals::GoalCommand::Clear { goal_id, revision }),
        "edit" => {
            let objective = objective.ok_or_else(|| harness_goals::GoalError::InvalidBlocker { reason: "edit requires a non-empty 'objective'".into() })?;
            Ok(harness_goals::GoalCommand::Edit { goal_id, objective, revision })
        }
        "block" => {
            let blocker = blocker.ok_or_else(|| harness_goals::GoalError::InvalidBlocker { reason: "block requires a (code, detail) reason".into() })?;
            Ok(harness_goals::GoalCommand::Block { goal_id, revision, blocker: (blocker.code, blocker.detail) })
        }
        other => Err(harness_goals::GoalError::InvalidBlocker { reason: format!("unknown action '{other}'") }),
    }
}
