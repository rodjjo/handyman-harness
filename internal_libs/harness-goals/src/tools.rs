//! Model-facing goal tools.
//!
//! The model interacts with the goal system **exclusively** through these tools —
//! [`create_goal`](create_goal), [`get_goal`](get_goal), [`update_goal`](update_goal).
//! Each is an ordinary [`Tool`] registered in the dispatch registry, so the model
//! discovers them via [`ToolWire::to_tool_definition`].
//!
//! Two authorities are enforced here (plan §10.1 / spec §4.1); they must not be
//! conflated:
//!
//! 1. **Goal-scoping authority** — `update_goal` / `get_goal` act only on the goal
//!    the caller is driving (`ctx.caller.goal_id`). A foreign `goal_id` is an
//!    authority error, and a `Background` caller (subagent / automated task) may
//!    not act on goals at all. This is what stops an agent from reaching over and
//!    changing a goal it was not asked to work on.
//! 2. **Creation authority** — `create_goal` is allowed on a direct human turn and
//!    on an agent turn (the agent may plan its own autonomous sub-goals). A
//!    `Background` caller (subagent / automated tool chain) is rejected, and the
//!    goal the agent creates is still subject to authority #1 afterwards.
//!
//! The tools resolve the *session's* [`GoalSystem`] through a [`GoalSystemResolver`]
//! closure keyed by the caller's `session_id` — the same `SessionId -> State` keying
//! pattern the filesystem observation policy uses. This lets a tool be registered
//! **once** (globally on the shared client) yet always mutate the correct per-session
//! goal registry, even under concurrent sessions.

use std::sync::Arc;

use harness_client::tools::{CallerContext, CallerSource, Tool, ToolError, ToolOptions};
use harness_surface::{GoalOrigin, GoalPhase};
use serde_json::Value;

use crate::errors::GoalError;
use crate::system::{GoalCommand, GoalSystem};

/// Resolves the [`GoalSystem`] backing a session from its id. `None` means the
/// session is unknown, so the tool reports an authority error rather than mutating
/// the wrong registry. A single shared resolver is built once (see `harness-core`'s
/// `add_goal_tools`) and closed over by every goal tool.
pub type GoalSystemResolver = Arc<dyn Fn(&str) -> Option<GoalSystem> + Send + Sync>;

/// The registered name of the `create_goal` tool.
pub const CREATE_GOAL_TOOL_NAME: &str = "create_goal";
/// The registered name of the `get_goal` tool.
pub const GET_GOAL_TOOL_NAME: &str = "get_goal";
/// The registered name of the `update_goal` tool.
pub const UPDATE_GOAL_TOOL_NAME: &str = "update_goal";

/// Build the model-facing goal tools, all resolving their `GoalSystem` through
/// `resolver` keyed by the caller's `session_id`.
pub fn goal_tools(resolver: GoalSystemResolver) -> Vec<Tool> {
    vec![create_goal_tool(resolver.clone()), get_goal_tool(resolver.clone()), update_goal_tool(resolver)]
}

/// Extract a required string argument, returning an authority/tool error message
/// (surfaced to the model) when it is missing or not a string.
fn str_arg<'a>(args: &'a Value, name: &str, arg: &str) -> Result<&'a str, ToolError> {
    match args.get(arg).and_then(|v| v.as_str()) {
        Some(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(ToolError::new(name, format!("missing or invalid '{arg}'"))),
    }
}

/// Format a snapshot as the compact status text a `get_goal` result reports.
fn status_line(snap: &crate::state::GoalSnapshot) -> String {
    match &snap.blocker {
        Some((code, message)) => format!(
            "Goal {} @v{}: {:?} (blocked: {} - {}).",
            snap.goal_id, snap.revision, snap.phase, code, message
        ),
        None => format!("Goal {} @v{}: {:?}.", snap.goal_id, snap.revision, snap.phase),
    }
}

fn not_found_or_conflict(tool: &str, err: &GoalError) -> ToolError {
    match err {
        GoalError::NotFound { goal_id } => ToolError::new(tool, format!("goal {goal_id} not found in this session")),
        GoalError::NotFoundByRevision { goal_id, revision } => {
            ToolError::new(tool, format!("goal {goal_id} is not at revision {revision}"))
        }
        GoalError::Conflict { expected, got } => ToolError::new(
            tool,
            format!("revision conflict: expected {expected}, stored {got}; the goal changed since you read it"),
        ),
        other => ToolError::new(tool, format!("{}", other)),
    }
}

/// Default autonomous-round cap applied when `create_goal` omits `max_goal_rounds`
/// (plan §18.4): a bounded, sensible default instead of unbounded autonomy. An explicit
/// `0` still means unlimited, and callers may pass any other cap.
const DEFAULT_MAX_GOAL_ROUNDS: u64 = 10;

/// `create_goal(objective, max_goal_rounds?)` — allowed for a direct human turn and
/// for an agent turn (the agent plans its own autonomous sub-goals); a `Background`
/// caller is rejected. Creates an Armed goal in the caller's session; the
/// orchestrator persists the resulting `GoalChange` after tool dispatch.
fn create_goal_tool(resolver: GoalSystemResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["objective"],
        "properties": {
            "objective": { "type": "string", "description": "The natural-language goal objective." },
            "max_goal_rounds": { "type": "integer", "description": "Maximum autonomous rounds (default 10; 0 = unlimited)." }
        }
    });
    Tool::new(
        CREATE_GOAL_TOOL_NAME,
        Some("Create an autonomous goal for the current session. A human and the agent may both create goals; a subagent or automated tool call is rejected.".to_string()),
        parameters,
        ToolOptions { parallel: true, ..Default::default() },
        Arc::new(move |ctx, args| {
            // `resolver` is an `Arc`; clone it (cheap, Copy) per call rather than
            // moving it into the returned future, so the `Fn` closure is reusable.
            let resolver = resolver.clone();
            Box::pin(async move {
                let tool = CREATE_GOAL_TOOL_NAME;
                // Creation authority: a human turn and an agent turn may both create a
                // goal; a `Background` (subagent / automated tool chain) caller may not.
                if ctx.caller.source == CallerSource::Background {
                    return Err(ToolError::new(tool, "create_goal is not available to subagents or automated tool chains"));
                }
                let objective = str_arg(&args, tool, "objective")?;
                let max_goal_rounds = args.get("max_goal_rounds").and_then(|v| v.as_u64()).unwrap_or(DEFAULT_MAX_GOAL_ROUNDS);
                let sid = ctx.caller.session_id.as_deref().unwrap_or_default();
                let system = resolver(sid).ok_or_else(|| ToolError::new(tool, "no goal system for this session"))?;
                // Priority authority: while the user has an Active goal, the agent may
                // not add one of its own — the user's goal comes first, and the agent is
                // expected to work it instead.
                if system.has_active_user_goal() {
                    return Err(ToolError::new(
                        tool,
                        "the user has an active goal; the agent may not create its own goal while a user goal is active",
                    ));
                }
                match system.create(objective, max_goal_rounds) {
                    Ok((snap, _evt)) => Ok(format!("Goal {} created: {}.", snap.goal_id, snap.objective)),
                    Err(err) => Err(ToolError::new(tool, format!("{}", err))),
                }
            })
        }),
    )
    .with_short_system_prompt("declare an autonomous goal with this tool instead of describing long-running work in prose.")
}

/// `get_goal(goal_id?)` — with a `goal_id`, read the goal the caller is driving (only an
/// **Active** one); without one, the session's *next goal to complete*.
///
/// The no-argument call is the agent's goal list, and it is deliberately a list of **one**:
/// the earliest Active goal in the order the goals were added — the same goal the round
/// driver picks. Complete, Paused and Blocked goals, and above all another session's goals,
/// never appear: the agent is told what to work on next, not asked to choose from a menu.
fn get_goal_tool(resolver: GoalSystemResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "goal_id": { "type": "string", "description": "The goal id to read. Omit it to get the active goal — the one goal to work on next." }
        }
    });
    Tool::new(
        GET_GOAL_TOOL_NAME,
        Some("Read the goal you are driving. Call it with no goal_id to get the active goal: the next one to complete. Foreign goal ids and subagent callers are rejected.".to_string()),
        parameters,
        ToolOptions { parallel: true, ..Default::default() },
        Arc::new(move |ctx, args| {
            // `resolver` is an `Arc`; clone it (cheap, Copy) per call rather than
            // moving it into the returned future, so the `Fn` closure is reusable.
            let resolver = resolver.clone();
            Box::pin(async move {
                let tool = GET_GOAL_TOOL_NAME;
                let sid = ctx.caller.session_id.as_deref().unwrap_or_default();
                let system = resolver(sid).ok_or_else(|| ToolError::new(tool, "no goal system for this session"))?;
                let Some(goal_id) = args.get("goal_id").and_then(|v| v.as_str()).map(str::trim).filter(|id| !id.is_empty()) else {
                    // No id: the session's next goal to complete, never more than one. A
                    // subagent may not read goals either, not even the list.
                    background_denied(&ctx.caller, tool)?;
                    return Ok(next_goal_line(&system));
                };
                authority_ok(&ctx.caller, goal_id, tool)?;
                match system.get(goal_id) {
                    Some(snap) if snap.phase == GoalPhase::Active => Ok(status_line(&snap)),
                    Some(snap) => Err(ToolError::new(tool, not_active_message(goal_id, snap.phase))),
                    None => Err(ToolError::new(tool, not_found_message(goal_id))),
                }
            })
        }),
    )
    .with_short_system_prompt("read the active goal (or the goal you are driving) with this tool instead of relying on what you remember.")
}

/// The agent's goal list, as one line: the session's earliest **Active** goal.
///
/// This is the goal the round driver would pick next, so an agent that has lost track of
/// the id — after a restart, or in a turn that is not a goal round — can always ask. If no
/// goal is Active (everything is Paused, Blocked or Complete) it says so rather than
/// offering finished or sleeping work.
fn next_goal_line(system: &GoalSystem) -> String {
    match next_active_goal(system) {
        Some(goal) => format!("The active goal is {} @v{}: {}", goal.goal_id, goal.revision, goal.objective),
        None => "There is no active goal in this session; nothing is waiting to be completed.".to_string(),
    }
}

/// The session's **current** goal: the earliest Active one, the goal the round driver works.
/// `None` when nothing is Active (every goal is Paused, Blocked or Complete).
fn next_active_goal(system: &GoalSystem) -> Option<crate::state::GoalView> {
    system.live_goals().into_iter().find(|goal| goal.phase == GoalPhase::Active)
}

/// What `update_goal` answers when the id it was handed is not the current goal.
///
/// With an active goal, the agent is told which goal that is — id **and** objective — so it
/// can act on it instead of the id it kept; with none, it is told the id it passed is not
/// active and sent to `get_goal` for the right one.
fn not_the_current_goal(goal_id: &str, active: Option<&crate::state::GoalView>) -> String {
    match active {
        Some(goal) => format!("the active goal is {} and the objective of it is {} check the goal again", goal.goal_id, goal.objective),
        None => format!(
            "the goal you passed {goal_id} is not active, use the tool {GET_GOAL_TOOL_NAME} to check if there is an active goal and get the correct id"
        ),
    }
}

/// The refusal for a goal that is not Active: it names the call that returns the goal the
/// agent should be working on, so the agent recovers instead of guessing an id.
fn not_active_message(goal_id: &str, phase: GoalPhase) -> String {
    format!("goal {goal_id} is {phase:?}, not Active; call {GET_GOAL_TOOL_NAME} with no goal_id to get the active goal")
}

/// The refusal for a goal this session does not have.
fn not_found_message(goal_id: &str) -> String {
    format!("goal {goal_id} not found in this session; call {GET_GOAL_TOOL_NAME} with no goal_id to get the active goal")
}

/// `update_goal(goal_id, action, revision?)` — allowed only on the goal the caller is
/// driving. Dispatches a lifecycle transition via [`GoalSystem::set_goal`].
///
/// Authority is **per origin**: the agent may `complete` any goal it is driving, but
/// `pause`/`resume` only a goal the agent itself created. A user-created goal is the
/// user's to manage — the agent's only action on it is to complete it (after verifying
/// the objective against the workspace).
fn update_goal_tool(resolver: GoalSystemResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["goal_id", "action"],
        "properties": {
            "goal_id": { "type": "string", "description": "The goal id to update." },
            "action": { "type": "string", "enum": ["pause", "resume", "complete"], "description": "The transition to request. pause/resume are allowed only on a goal the agent created." },
            "revision": { "type": "integer", "description": "The revision you read the goal at (for conflict detection)." }
        }
    });
    Tool::new(
        UPDATE_GOAL_TOOL_NAME,
        Some("Update the goal you are working on: 'complete' the active goal, but 'pause'/'resume' only a goal the agent created. A user-created goal may only be completed. Passing any other goal id answers with the active goal and its objective. Subagent callers are rejected.".to_string()),
        parameters,
        ToolOptions { parallel: true, ..Default::default() },
        Arc::new(move |ctx, args| {
            // `resolver` is an `Arc`; clone it (cheap, Copy) per call rather than
            // moving it into the returned future, so the `Fn` closure is reusable.
            let resolver = resolver.clone();
            Box::pin(async move {
                let tool = UPDATE_GOAL_TOOL_NAME;
                let goal_id = str_arg(&args, tool, "goal_id")?;
                let action = str_arg(&args, tool, "action")?;
                // A subagent may not touch goals at all — checked before anything is read, so
                // the refusal never leaks which goal is active.
                background_denied(&ctx.caller, tool)?;

                // Optional revision gate: the caller must have read the goal at `revision`
                // (or omitted it). A stale read is a conflict, never a silent mutation.
                let revision = args.get("revision").and_then(|v| v.as_u64()).map(|x| x as u32);

                let sid = ctx.caller.session_id.as_deref().unwrap_or_default();
                let system = resolver(sid).ok_or_else(|| ToolError::new(tool, "no goal system for this session"))?;

                // The **current** goal is the session's active one — the earliest Active goal,
                // which is the goal the round driver is working. A call that names anything
                // else (a stale id, another goal, a finished one) is answered with that goal,
                // so the agent corrects itself instead of finishing the wrong work.
                let active = next_active_goal(&system);
                let names_active = active.as_ref().map(|goal| goal.goal_id.as_str()) == Some(goal_id);
                let driving = ctx.caller.goal_id.as_deref() == Some(goal_id);
                match action {
                    // `complete` is for the goal being worked, so it must be the active one.
                    "complete" if !names_active => return Err(ToolError::new(tool, not_the_current_goal(&goal_id, active.as_ref()))),
                    // Pause/resume are the agent's own goal's lifecycle: it may still manage a
                    // goal it paused (which is by definition no longer the active one).
                    "pause" | "resume" if !names_active && !driving => {
                        return Err(ToolError::new(tool, not_the_current_goal(&goal_id, active.as_ref())))
                    }
                    _ => {}
                }

                // Resolve the requested revision: if omitted, take the current revision.
                let current = system
                    .get(&goal_id)
                    .ok_or_else(|| ToolError::new(tool, not_the_current_goal(&goal_id, active.as_ref())))?;
                let rev = revision.unwrap_or(current.revision);

                let command = match action {
                    "complete" => GoalCommand::Complete { goal_id: goal_id.to_string(), revision: rev },
                    // Pause/resume belong to the goal's creator. The agent may only manage
                    // a goal it created; a user-created goal may only be completed.
                    "pause" | "resume" => {
                        if current.origin != GoalOrigin::Agent {
                            return Err(ToolError::new(
                                tool,
                                format!("'{action}' is only allowed on a goal the agent created; this goal belongs to the user, who may only ask the agent to complete it"),
                            ));
                        }
                        if action == "pause" {
                            GoalCommand::Pause { goal_id: goal_id.to_string(), revision: rev }
                        } else {
                            GoalCommand::Resume { goal_id: goal_id.to_string(), revision: rev }
                        }
                    }
                    other => return Err(ToolError::new(tool, format!("unknown action '{other}'"))),
                };

                match system.set_goal(command) {
                    Ok((snap, _evt)) => Ok(format!("Goal {} is now {:?}.", snap.goal_id, snap.phase)),
                    Err(err) => Err(not_found_or_conflict(tool, &err)),
                }
            })
        }),
    )
    .with_short_system_prompt("mark a goal complete, or pause/resume it, with this tool as soon as the work's state changes.")
}

/// Goal-scoping authority: the caller may act only on `goal_id`, and a `Background`
/// caller may not act on goals at all. Returns an authority error otherwise.
fn authority_ok(caller: &CallerContext, goal_id: &str, tool: &str) -> Result<(), ToolError> {
    background_denied(caller, tool)?;
    if caller.goal_id.as_deref() != Some(goal_id) {
        return Err(ToolError::new(tool, format!("you may only act on the goal you are driving; {goal_id} is not your goal")));
    }
    Ok(())
}

/// The subagent fence on its own, for the calls that take no `goal_id` (the goal list).
fn background_denied(caller: &CallerContext, tool: &str) -> Result<(), ToolError> {
    if caller.source == CallerSource::Background {
        return Err(ToolError::new(tool, "goal operations are not available to subagents or automated tool chains"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_client::tools::ToolResult;

    /// Build the goal tools over `system`, with a resolver that returns `system` for
    /// any session id (tests do not exercise per-session keying).
    fn tools(system: GoalSystem) -> Vec<Tool> {
        let resolver: GoalSystemResolver = Arc::new(move |_sid| Some(system.clone()));
        goal_tools(resolver)
    }

    fn find<'a>(tools: &'a [Tool], name: &str) -> &'a Tool {
        tools.iter().find(|t| t.name() == name).unwrap_or_else(|| panic!("no tool named {name}"))
    }

    /// Invoke one tool with the given args and caller context, returning its result.
    async fn call(tools: &[Tool], name: &str, args: Value, caller: CallerContext) -> ToolResult {
        find(tools, name).spawn("call".to_string(), args, caller).await
    }

    fn obj(objective: &str) -> Value {
        serde_json::json!({ "objective": objective, "max_goal_rounds": 5 })
    }

    #[tokio::test]
    async fn create_goal_allowed_for_human_and_agent_but_not_background() {
        let tools = tools(GoalSystem::new());
        // A direct human turn may create a goal.
        let ok = call(&tools, CREATE_GOAL_TOOL_NAME, obj("ship it"), CallerContext::human()).await.unwrap();
        assert!(ok.starts_with("Goal ") && ok.contains("created"));
        // An agent turn may create its own autonomous sub-goal too.
        let ok = call(&tools, CREATE_GOAL_TOOL_NAME, obj("agent sub-goal"), CallerContext::agent("s1", "g1", 1)).await.unwrap();
        assert!(ok.contains("created"), "an agent may create a goal, got: {ok}");
        // A background/subagent caller may not.
        let rejected = call(&tools, CREATE_GOAL_TOOL_NAME, obj("nope"), CallerContext::background("s1", "g1", 1)).await.unwrap_err();
        assert!(rejected.message.contains("not available to subagents"), "got: {}", rejected.message);
    }

    #[tokio::test]
    async fn an_agent_goal_does_not_widen_the_scoping_guard() {
        // Creating a goal must not let the agent reach goals it is not driving: the
        // scoping guard is unchanged, so a foreign goal is still rejected.
        let system = GoalSystem::new();
        let tools = tools(system.clone());
        call(&tools, CREATE_GOAL_TOOL_NAME, obj("agent sub-goal"), CallerContext::agent("s1", "g1", 1)).await.unwrap();
        let created = system.get_goals().into_iter().next().expect("one goal");
        let foreign = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": created.goal_id }), CallerContext::agent("s1", "some-other-goal", 1)).await.unwrap_err();
        assert!(foreign.message.contains("not your goal"), "got: {}", foreign.message);
    }

    #[tokio::test]
    async fn create_goal_defaults_to_a_bounded_round_cap() {
        let system = GoalSystem::new();
        let tools = tools(system.clone());
        // Omitting `max_goal_rounds` applies the bounded default (plan §18.4) rather than
        // unbounded autonomy; an explicit 0 would still mean unlimited.
        call(&tools, CREATE_GOAL_TOOL_NAME, serde_json::json!({ "objective": "default cap" }), CallerContext::human()).await.unwrap();
        let view = system.get_goals().into_iter().next().expect("one goal created");
        assert_eq!(view.max_goal_rounds, DEFAULT_MAX_GOAL_ROUNDS, "omitted max_goal_rounds gets the bounded default");
        assert!(view.max_goal_rounds > 0, "the default is a real cap, not unlimited");
    }

    #[tokio::test]
    async fn update_goal_on_a_goal_that_is_not_the_current_one_names_the_active_goal() {
        // The agent corrects itself from the answer, so the answer must carry the goal to act
        // on: the active goal with its objective while there is one, and a pointer at
        // `get_goal` when there is not.
        let system = GoalSystem::new();
        let (snap, _e) = system.create("do a thing", 5).unwrap();
        let id = snap.goal_id.clone();
        let rev = snap.revision;
        let tools = tools(system.clone());

        // The id is not the active goal: the answer names the active goal and its objective.
        let err = call(
            &tools,
            UPDATE_GOAL_TOOL_NAME,
            serde_json::json!({ "goal_id": "foreign-id", "action": "complete", "revision": rev }),
            CallerContext::agent("s1", snap.goal_id.clone(), rev),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.message,
            format!("the active goal is {id} and the objective of it is do a thing check the goal again"),
            "the active goal is named with its objective",
        );

        // The current goal itself can be completed…
        let res = call(&tools, UPDATE_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": id, "action": "complete", "revision": rev }), CallerContext::agent("s1", snap.goal_id.clone(), rev)).await.unwrap();
        assert!(res.contains("Complete"), "got: {res}");

        // …and with nothing Active left, naming a goal says so and sends the agent to `get_goal`.
        let err = call(
            &tools,
            UPDATE_GOAL_TOOL_NAME,
            serde_json::json!({ "goal_id": id, "action": "complete" }),
            CallerContext::agent("s1", snap.goal_id.clone(), rev),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.message,
            format!("the goal you passed {id} is not active, use the tool get_goal to check if there is an active goal and get the correct id"),
        );
    }

    #[tokio::test]
    async fn an_agent_may_pause_or_resume_only_a_goal_it_created() {
        // Pause/resume belong to the goal's creator. The agent may manage a goal it
        // created; a user-created goal may only be *completed* by the agent.
        let system = GoalSystem::new();
        let (agent_goal, _e) = system.create("agent goal", 5).unwrap();
        let (user_goal, _e) = system.create_paused("user goal", 5).unwrap();
        system
            .set_goal(GoalCommand::Resume { goal_id: user_goal.goal_id.clone(), revision: user_goal.revision })
            .unwrap();
        let user_rev = system.get(&user_goal.goal_id).unwrap().revision;
        let tools = tools(system.clone());

        // The agent may pause and resume a goal it created.
        let res = call(
            &tools,
            UPDATE_GOAL_TOOL_NAME,
            serde_json::json!({ "goal_id": agent_goal.goal_id, "action": "pause", "revision": agent_goal.revision }),
            CallerContext::agent("s1", agent_goal.goal_id.clone(), agent_goal.revision),
        )
        .await
        .unwrap();
        assert!(res.contains("Paused"), "the agent may pause its own goal, got: {res}");
        let agent_rev = system.get(&agent_goal.goal_id).unwrap().revision;
        let res = call(
            &tools,
            UPDATE_GOAL_TOOL_NAME,
            serde_json::json!({ "goal_id": agent_goal.goal_id, "action": "resume", "revision": agent_rev }),
            CallerContext::agent("s1", agent_goal.goal_id.clone(), agent_rev),
        )
        .await
        .unwrap();
        assert!(res.contains("Active"), "the agent may resume its own goal, got: {res}");

        // A user-created goal: pause/resume are rejected…
        for action in ["pause", "resume"] {
            let err = call(
                &tools,
                UPDATE_GOAL_TOOL_NAME,
                serde_json::json!({ "goal_id": user_goal.goal_id, "action": action, "revision": user_rev }),
                CallerContext::agent("s1", user_goal.goal_id.clone(), user_rev),
            )
            .await
            .unwrap_err();
            assert!(
                err.message.contains("only allowed on a goal the agent created"),
                "the agent must not {action} a user goal, got: {}",
                err.message,
            );
        }
        assert_eq!(system.get(&user_goal.goal_id).unwrap().phase, harness_surface::GoalPhase::Active);
        // …while completing it is allowed — once it is the goal being worked. With two Active
        // goals only the earliest is the current one, so the agent's own goal is paused first.
        let agent_rev = system.get(&agent_goal.goal_id).unwrap().revision;
        system
            .set_goal(GoalCommand::Pause { goal_id: agent_goal.goal_id.clone(), revision: agent_rev })
            .unwrap();
        let res = call(
            &tools,
            UPDATE_GOAL_TOOL_NAME,
            serde_json::json!({ "goal_id": user_goal.goal_id, "action": "complete", "revision": user_rev }),
            CallerContext::agent("s1", user_goal.goal_id.clone(), user_rev),
        )
        .await
        .unwrap();
        assert!(res.contains("Complete"), "the agent may complete a user goal, got: {res}");
    }

    #[tokio::test]
    async fn an_active_user_goal_blocks_agent_creation() {
        // The user's goals have max priority: while one is Active the agent may not add
        // a goal of its own. A Paused user goal does not block; an agent goal may still
        // be created then (the user's create/activate purges it).
        let system = GoalSystem::new();
        let tools = tools(system.clone());
        call(&tools, CREATE_GOAL_TOOL_NAME, obj("agent plan"), CallerContext::agent("s1", "g0", 1)).await.unwrap();

        let (user_goal, _e) = system.create_paused("user goal", 5).unwrap();
        // Paused: still allowed.
        let ok = call(&tools, CREATE_GOAL_TOOL_NAME, obj("another agent plan"), CallerContext::agent("s1", "g0", 1)).await.unwrap();
        assert!(ok.contains("created"), "a Paused user goal does not block creation, got: {ok}");

        // Active: blocked.
        system
            .set_goal(GoalCommand::Resume { goal_id: user_goal.goal_id.clone(), revision: user_goal.revision })
            .unwrap();
        let err = call(&tools, CREATE_GOAL_TOOL_NAME, obj("blocked plan"), CallerContext::agent("s1", "g0", 1)).await.unwrap_err();
        assert!(err.message.contains("user has an active goal"), "got: {}", err.message);
    }

    #[tokio::test]
    async fn background_caller_cannot_act_on_goals() {
        let system = GoalSystem::new();
        let (snap, _e) = system.create("do a thing", 5).unwrap();
        let tools = tools(system);
        let res = call(&tools, UPDATE_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": snap.goal_id, "action": "complete" }), CallerContext::background("s1", snap.goal_id.clone(), snap.revision)).await;
        assert!(res.unwrap_err().message.contains("not available to subagents"), "background call should be denied");
    }

    #[tokio::test]
    async fn get_goal_scoped_to_the_driving_goal() {
        let system = GoalSystem::new();
        let (snap, _e) = system.create("do a thing", 5).unwrap();
        let tools = tools(system);
        // Reading the driving goal works.
        let res = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": snap.goal_id }), CallerContext::agent("s1", snap.goal_id.clone(), snap.revision)).await.unwrap();
        assert!(res.contains(&format!("{:?}", snap.phase)), "got: {res}");
        // Reading a foreign goal is rejected.
        let err = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": "foreign" }), CallerContext::agent("s1", snap.goal_id.clone(), snap.revision)).await.unwrap_err();
        assert!(err.message.contains("not your goal"), "got: {}", err.message);
    }

    #[tokio::test]
    async fn get_goal_without_an_id_lists_only_the_next_active_goal() {
        // The agent's goal list is one goal: the earliest **Active** one, which is the goal
        // the round driver would pick next. Finished and sleeping goals are not on it — an
        // agent that has lost its place must not be offered a choice, or finished work.
        let system = GoalSystem::new();
        let (paused, _e) = system.create_paused("a goal the user has not resumed", 5).unwrap();
        let (first, _e) = system.create("the first objective", 5).unwrap();
        let (second, _e) = system.create("the second objective", 5).unwrap();
        let (done, _e) = system.create("an objective already finished", 5).unwrap();
        system.complete(&done.goal_id, done.revision).unwrap();
        let tools = tools(system.clone());

        let listed = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({}), CallerContext::agent("s1", first.goal_id.clone(), first.revision)).await.unwrap();
        assert!(listed.contains(&first.goal_id), "the first Active goal is listed: {listed}");
        assert!(listed.contains("the first objective"), "…with its objective: {listed}");
        assert!(listed.contains(&format!("@v{}", first.revision)), "…and the revision to act on: {listed}");
        for absent in [&second.goal_id, &paused.goal_id, &done.goal_id, &paused.objective, &second.objective, &done.objective] {
            assert!(!listed.contains(absent.as_str()), "the list is never longer than one goal: {listed}");
        }

        // As the goal in front is completed, the list advances to the next one to complete.
        system.complete(&first.goal_id, system.get(&first.goal_id).unwrap().revision).unwrap();
        let listed = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({}), CallerContext::agent("s1", second.goal_id.clone(), second.revision)).await.unwrap();
        assert!(listed.contains(&second.goal_id) && listed.contains("the second objective"), "the next goal is listed: {listed}");
        assert!(!listed.contains(&first.goal_id), "a completed goal is not listed: {listed}");

        // With nothing Active there is no next goal, and none of the sleeping or finished
        // ones are offered in its place.
        system.complete(&second.goal_id, system.get(&second.goal_id).unwrap().revision).unwrap();
        let listed = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({}), CallerContext::agent("s1", second.goal_id.clone(), second.revision)).await.unwrap();
        assert!(listed.contains("no active goal"), "an empty list says so: {listed}");
        assert!(!listed.contains(&paused.goal_id) && !listed.contains(&done.goal_id), "and still names no goal: {listed}");
    }

    #[tokio::test]
    async fn get_goal_without_an_id_is_scoped_to_the_callers_session() {
        // Two sessions, two registries: the list is the caller's own goals only.
        let mine = GoalSystem::new();
        let theirs = GoalSystem::new();
        let (my_goal, _e) = mine.create("my objective", 5).unwrap();
        let (their_goal, _e) = theirs.create("their objective", 5).unwrap();
        let resolver: GoalSystemResolver = Arc::new(move |sid: &str| if sid == "mine" { Some(mine.clone()) } else { Some(theirs.clone()) });
        let tools = goal_tools(resolver);

        let listed = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({}), CallerContext::agent("mine", my_goal.goal_id.clone(), my_goal.revision)).await.unwrap();
        assert!(listed.contains("my objective"), "the caller sees its own goal: {listed}");
        assert!(!listed.contains(&their_goal.goal_id) && !listed.contains("their objective"), "never another session's goal: {listed}");

        // A subagent may not read the list either: the fence is on goals, not on ids.
        let denied = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({}), CallerContext::background("mine", my_goal.goal_id.clone(), my_goal.revision)).await.unwrap_err();
        assert!(denied.message.contains("not available to subagents"), "got: {}", denied.message);
    }

    #[tokio::test]
    async fn reading_or_completing_a_goal_that_is_not_active_points_at_the_active_goal() {
        // A goal that is not Active is not the work: the refusal must tell the agent how to
        // find the one that is, instead of leaving it to guess another id.
        let system = GoalSystem::new();
        let (paused, _e) = system.create_paused("the user paused this", 5).unwrap();
        let (done, _e) = system.create("already finished", 5).unwrap();
        system.complete(&done.goal_id, done.revision).unwrap();
        let tools = tools(system.clone());
        let pointer = format!("call {GET_GOAL_TOOL_NAME} with no goal_id to get the active goal");

        let read = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": paused.goal_id }), CallerContext::agent("s1", paused.goal_id.clone(), paused.revision)).await.unwrap_err();
        assert!(read.message.contains("Paused, not Active"), "the phase is named: {}", read.message);
        assert!(read.message.contains(&pointer), "the active-goal call is named: {}", read.message);

        // `complete` is refused with the same recovery: with nothing Active, the id it passed
        // is rejected and `get_goal` is named. The paused goal is not completed behind the
        // user's back, and an already-finished one is not re-completed either.
        for goal_id in [&paused.goal_id, &done.goal_id] {
            let completed = call(&tools, UPDATE_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": goal_id, "action": "complete" }), CallerContext::agent("s1", goal_id.clone(), 1)).await.unwrap_err();
            assert_eq!(
                completed.message,
                format!("the goal you passed {goal_id} is not active, use the tool get_goal to check if there is an active goal and get the correct id"),
            );
        }
        assert_eq!(system.get(&paused.goal_id).unwrap().phase, GoalPhase::Paused, "the paused goal was not completed behind the user's back");

        let read = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": done.goal_id }), CallerContext::agent("s1", done.goal_id.clone(), done.revision)).await.unwrap_err();
        assert!(read.message.contains("Complete, not Active"), "got: {}", read.message);

        // A goal this session does not have points at the same call.
        let missing = call(&tools, GET_GOAL_TOOL_NAME, serde_json::json!({ "goal_id": "no-such-goal" }), CallerContext::agent("s1", "no-such-goal", 1)).await.unwrap_err();
        assert!(missing.message.contains("not found in this session") && missing.message.contains(&pointer), "got: {}", missing.message);
    }

    #[test]
    fn tool_json_schemas_describe_required_arguments() {
        let system = GoalSystem::new();
        let tools = tools(system);
        let create = find(&tools, CREATE_GOAL_TOOL_NAME).parameters();
        assert_eq!(create["required"], serde_json::json!(["objective"]));
        let update = find(&tools, UPDATE_GOAL_TOOL_NAME).parameters();
        assert_eq!(update["required"], serde_json::json!(["goal_id", "action"]));
        // `get_goal` takes no required argument: omitting `goal_id` is the goal list.
        let get = find(&tools, GET_GOAL_TOOL_NAME).parameters();
        assert!(get.get("required").is_none(), "get_goal requires nothing: {get}");
    }
}
