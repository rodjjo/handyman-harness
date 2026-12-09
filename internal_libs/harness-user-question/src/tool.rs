//! The `ask_user_question` tool itself: its schema, its description, the
//! [`UserQuestionAsker`] seam, and the handler that suspends the turn.
//!
//! ## How the turn suspends
//!
//! The handler does **not** poll and does not talk to the model: it validates the
//! arguments, resolves the session through the injected resolver, and asks the
//! session to open a question. The session pushes the question to the browser and
//! hands back a `oneshot` receiver. Awaiting that receiver blocks the tool call —
//! and because the harness's dispatch loop joins every tool call of the round
//! before it issues the next completion request, the *turn* is suspended for
//! free, with no tokens spent and no extra request. When the user answers (or
//! aborts/cancels), the session sends on the channel and the handler returns the
//! canonical compact JSON tool result.

use std::sync::Arc;

use harness_client::tools::{CallerContext, CallerSource, Tool, ToolError, ToolOptions};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::error::UserQuestionError;
use crate::types::{answer_result, UserAnswer, UserQuestion};
use crate::validate::validate_questions;

/// The registered name of the tool.
pub const ASK_USER_QUESTION_TOOL_NAME: &str = "ask_user_question";

/// The channel the session resolves when the user answers, aborts, or dismisses.
///
/// `Ok(answers)` is a submitted batch; `Err(error)` is the taxonomy error the
/// handler should surface (e.g. `ASK_ABORTED`). A *dropped* sender (the session
/// vanished mid-wait) is treated as `ASK_CANCELLED`.
pub type AnswerReceiver = oneshot::Receiver<Result<Vec<UserAnswer>, UserQuestionError>>;

/// Where a question goes: the session that owns the turn.
///
/// `harness-httpd` implements this over its `SessionBridge` (pending-question
/// registry + browser broadcast), so this crate never depends on the server. The
/// implementation is synchronous — it registers the pending question, broadcasts
/// it, and returns the receiver without waiting — so the handler owns the await.
pub trait UserQuestionAsker: Send + Sync {
    /// Open a question for `caller`'s session and return the channel that resolves
    /// when it is answered, aborted, or cancelled.
    fn ask(&self, caller: &CallerContext, questions: Vec<UserQuestion>) -> Result<AnswerReceiver, UserQuestionError>;
}

/// Resolves the [`UserQuestionAsker`] owning a session from its id. A single
/// shared resolver is built once (see `harness-core`'s `add_user_question_tools`)
/// and closed over by the tool.
pub type UserQuestionAskerResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn UserQuestionAsker>> + Send + Sync>;

/// The tool's parameter schema, exactly as specified (spec §2.1).
///
/// Question and option objects stay open (`additionalProperties: true`) so a
/// harness extension — or a newer model — can carry extra attributes that an older
/// one ignores.
pub fn parameter_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["questions"],
        "properties": {
            "questions": {
                "type": "array",
                "description": "Questions to ask the user before continuing.",
                "items": {
                    "type": "object",
                    "required": ["id", "question"],
                    "additionalProperties": true,
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": "Stable id for this question; echoed in the answer."
                        },
                        "question": {
                            "type": "string",
                            "description": "The specific question to ask the user."
                        },
                        "header": {
                            "type": "string",
                            "description": "Optional short heading for the question, such as \"Confirm\" or \"Choose Mode\"."
                        },
                        "options": {
                            "type": "array",
                            "description": "Optional choices to show the user. If you recommend one, put it first and append \"(Recommended)\" to that label.",
                            "items": {
                                "type": "object",
                                "required": ["label"],
                                "additionalProperties": true,
                                "properties": {
                                    "label": {
                                        "type": "string",
                                        "description": "Short user-facing option label."
                                    },
                                    "description": {
                                        "type": "string",
                                        "description": "One sentence explaining the tradeoff or impact."
                                    }
                                }
                            }
                        },
                        "multi_select": {
                            "type": "boolean",
                            "description": "Whether the user may select more than one option. Defaults to false."
                        },
                        "detail": {
                            "type": "string",
                            "description": "Optional long-form context (a plan, a diff) shown in a scrollable body."
                        },
                        "intent": {
                            "type": "object",
                            "description": "Optional presentation template, e.g. {\"kind\":\"plan-review\",\"approve\":\"<label>\"}.",
                            "required": ["kind", "approve"],
                            "properties": {
                                "kind": { "type": "string" },
                                "approve": { "type": "string" }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// The model-facing description: the spec's text plus the guidance that makes the
/// tool useful (when to ask, how to recommend, how to batch).
pub fn tool_description() -> String {
    "Ask the user a concise question when you need confirmation, a choice, or missing information before proceeding. \
     Prefer asking over guessing whenever several reasonable approaches exist and the choice is genuinely the user's: \
     the turn pauses, without spending tokens, until the user answers in the browser. Send one or more questions, each \
     with a stable id that will be echoed in the answer — batch every question of one decision point into a single call. \
     If you recommend an option, put it first and append \" (Recommended)\" to its label. Leave `options` out for a \
     free-form answer, and set `multi_select` when several choices may apply at once."
        .to_string()
}

/// Build the `ask_user_question` tool.
///
/// `resolver` finds the session that owns the turn. The tool is cancellable but
/// has **no timeout**: waiting for the user is the point, so the deadline is
/// whatever the user takes (the turn is aborted or cancelled explicitly).
pub fn ask_user_question_tool(resolver: UserQuestionAskerResolver) -> Tool {
    let description = tool_description();
    let schema = parameter_schema();
    let handler: harness_client::tools::ToolHandler = Arc::new(move |ctx, args| {
        let resolver = resolver.clone();
        Box::pin(async move {
            if ctx.is_cancelled() {
                return Err(ToolError::cancelled(&ctx.tool_name));
            }
            // (1) Argument validation, exactly as specified.
            let questions = validate_questions(&args).map_err(UserQuestionError::into_tool_error)?;
            // (2) Authority: only the live root agent of a session may prompt the
            // single user. A subagent reports its unresolved questions instead.
            let caller = &ctx.caller;
            if caller.source == CallerSource::Background {
                return Err(UserQuestionError::DelegatedCaller.into_tool_error());
            }
            let session_id = caller
                .session_id
                .as_deref()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| UserQuestionError::CallerNotLive.into_tool_error())?;
            let asker = resolver(session_id).ok_or_else(|| UserQuestionError::CallerNotLive.into_tool_error())?;
            // (3) Register the question and suspend here until it resolves.
            let receiver = asker.ask(caller, questions).map_err(UserQuestionError::into_tool_error)?;
            match receiver.await {
                Ok(Ok(answers)) => Ok(answer_result(answers)),
                Ok(Err(err)) => Err(err.into_tool_error()),
                // The session dropped the sender without resolving: the question can
                // no longer be answered, so report it as a cancellation.
                Err(_) => Err(UserQuestionError::AskCancelled.into_tool_error()),
            }
        })
    });
    Tool::builder(ASK_USER_QUESTION_TOOL_NAME, Some(description), schema)
        .short_system_prompt("ask the user with this tool instead of guessing whenever a choice is genuinely theirs.")
        .options(ToolOptions { timeout: None, cancellable: true, ..ToolOptions::default() })
        .handler(handler)
}

/// The model-facing user-question tools (currently just `ask_user_question`).
pub fn user_question_tools(resolver: UserQuestionAskerResolver) -> Vec<Tool> {
    vec![ask_user_question_tool(resolver)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn agent_caller(session: &str) -> CallerContext {
        CallerContext { source: CallerSource::Agent, ..CallerContext::human_session(session) }
    }

    /// An asker that records what it was asked and resolves from a queue of
    /// pre-seeded outcomes (so the test drives "the user answered").
    #[derive(Default)]
    struct StubAsker {
        asked: Mutex<Vec<Vec<UserQuestion>>>,
        outcomes: Mutex<Vec<Result<Vec<UserAnswer>, UserQuestionError>>>,
        immediate_error: Mutex<Option<UserQuestionError>>,
    }

    impl UserQuestionAsker for StubAsker {
        fn ask(&self, _caller: &CallerContext, questions: Vec<UserQuestion>) -> Result<AnswerReceiver, UserQuestionError> {
            if let Some(err) = self.immediate_error.lock().unwrap().take() {
                return Err(err);
            }
            self.asked.lock().unwrap().push(questions);
            let (tx, rx) = oneshot::channel();
            let outcome = self
                .outcomes
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Ok(vec![UserAnswer::skipped("q")]));
            tx.send(outcome).expect("the receiver is alive");
            Ok(rx)
        }
    }

    fn resolver_for(asker: Arc<StubAsker>) -> UserQuestionAskerResolver {
        Arc::new(move |id: &str| (id == "s1").then(|| asker.clone() as Arc<dyn UserQuestionAsker>))
    }

    fn args() -> Value {
        serde_json::json!({ "questions": [{
            "id": "q",
            "question": "Which way?",
            "options": [{ "label": "A (Recommended)" }, { "label": "B" }]
        }] })
    }

    #[tokio::test]
    async fn the_tool_returns_the_compact_answer_json() {
        let asker = Arc::new(StubAsker {
            asked: Mutex::new(Vec::new()),
            outcomes: Mutex::new(vec![Ok(vec![UserAnswer {
                id: "q".into(),
                selected: vec!["A (Recommended)".into()],
                custom: None,
            }])]),
            immediate_error: Mutex::new(None),
        });
        let tool = ask_user_question_tool(resolver_for(asker.clone()));
        let result = tool.spawn("call-1".into(), args(), agent_caller("s1")).await.expect("answered");
        assert_eq!(result, r#"{"answers":[{"id":"q","selected":["A (Recommended)"]}]}"#);
        assert_eq!(asker.asked.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_delegated_caller_is_rejected_before_anything_is_asked() {
        let asker = Arc::new(StubAsker::default());
        let tool = ask_user_question_tool(resolver_for(asker.clone()));
        let background = CallerContext { source: CallerSource::Background, ..CallerContext::human_session("s1") };
        let err = tool.spawn("call-1".into(), args(), background).await.expect_err("delegated");
        assert!(err.message.contains("[DELEGATED_CALLER]"), "{}", err.message);
        assert!(err.message.contains("owned by another live agent"), "{}", err.message);
        assert!(asker.asked.lock().unwrap().is_empty(), "nothing reached the user");
    }

    #[tokio::test]
    async fn a_call_without_a_live_session_is_rejected() {
        let tool = ask_user_question_tool(resolver_for(Arc::new(StubAsker::default())));
        let err = tool.spawn("call-1".into(), args(), CallerContext::human()).await.expect_err("no session");
        assert!(err.message.contains("[CALLER_NOT_LIVE]"), "{}", err.message);

        let err = tool
            .spawn("call-2".into(), args(), agent_caller("other"))
            .await
            .expect_err("unknown session");
        assert!(err.message.contains("[CALLER_NOT_LIVE]"), "{}", err.message);
    }

    #[tokio::test]
    async fn an_empty_batch_is_rejected_with_the_specs_error() {
        let tool = ask_user_question_tool(resolver_for(Arc::new(StubAsker::default())));
        let err = tool
            .spawn("call-1".into(), serde_json::json!({ "questions": [] }), agent_caller("s1"))
            .await
            .expect_err("empty");
        assert!(err.message.contains("[EMPTY_QUESTIONS]"), "{}", err.message);
    }

    #[tokio::test]
    async fn an_asker_refusal_and_a_queued_outcome_both_surface() {
        let refused = Arc::new(StubAsker {
            immediate_error: Mutex::new(Some(UserQuestionError::NoProvider)),
            ..StubAsker::default()
        });
        let tool = ask_user_question_tool(resolver_for(refused));
        let err = tool.spawn("call-1".into(), args(), agent_caller("s1")).await.expect_err("refused");
        assert!(err.message.contains("[NO_PROVIDER]"), "{}", err.message);

        let cancelled = Arc::new(StubAsker {
            outcomes: Mutex::new(vec![Err(UserQuestionError::AskCancelled)]),
            ..StubAsker::default()
        });
        let tool = ask_user_question_tool(resolver_for(cancelled));
        let err = tool.spawn("call-1".into(), args(), agent_caller("s1")).await.expect_err("cancelled");
        assert!(err.message.contains("[ASK_CANCELLED]"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_dropped_answer_channel_reads_as_cancelled() {
        struct DroppingAsker;
        impl UserQuestionAsker for DroppingAsker {
            fn ask(&self, _caller: &CallerContext, _questions: Vec<UserQuestion>) -> Result<AnswerReceiver, UserQuestionError> {
                let (tx, rx) = oneshot::channel();
                drop(tx);
                Ok(rx)
            }
        }
        let resolver: UserQuestionAskerResolver = Arc::new(|_id: &str| Some(Arc::new(DroppingAsker)));
        let tool = ask_user_question_tool(resolver);
        let err = tool.spawn("call-1".into(), args(), agent_caller("s1")).await.expect_err("dropped");
        assert!(err.message.contains("[ASK_CANCELLED]"), "{}", err.message);
    }

    #[test]
    fn the_schema_and_description_match_the_spec() {
        let schema = parameter_schema();
        assert_eq!(schema["required"][0], "questions");
        assert_eq!(schema["properties"]["questions"]["items"]["required"][0], "id");
        assert_eq!(schema["properties"]["questions"]["items"]["properties"]["multi_select"]["type"], "boolean");
        assert_eq!(schema["properties"]["questions"]["items"]["additionalProperties"], true);
        let description = tool_description();
        assert!(description.contains("(Recommended)"), "{description}");
        assert!(description.contains("id"), "{description}");
    }
}
