//! # harness-user-question
//!
//! The model-facing **`ask_user_question`** tool: human-in-the-loop
//! disambiguation, confirmations, and decision points on a single-node harness
//! with one browser attached.
//!
//! The crate owns the *protocol* and the *tool*; it owns no transport and no
//! session state, so it layers exactly like the harness's other session-scoped
//! tools (`todo_write`):
//!
//! ```text
//!   model ──► ask_user_question (this crate: schema + validation + authority)
//!                    │  ask(caller, questions)
//!                    ▼
//!            UserQuestionAsker  ◄── harness-httpd's SessionBridge
//!                    │                 (pending registry + browser broadcast)
//!                    ▼
//!            AnswerReceiver (oneshot) ──► compact {"answers":[…]} tool result
//! ```
//!
//! ## Turn suspension without token usage
//!
//! The tool's handler awaits a `oneshot` receiver. The harness dispatches every
//! tool call of a round and joins them before it sends the next completion
//! request, so awaiting here suspends the **turn**: no polling and no request
//! reaches the external model server while the user decides. The session resolves
//! the channel when the user submits, aborts (Stop Generation), or dismisses the
//! prompt — never by polling.
//!
//! ## Guarantees
//!
//! 1. **Validated batches** — a non-empty `questions` array with unique ids and
//!    unique option labels; a malformed batch fails in the taxonomy
//!    ([`UserQuestionError`]) before the user ever sees it.
//! 2. **Root-agent authority** — only a session-scoped, non-delegated turn may
//!    prompt the human ([`UserQuestionError::DelegatedCaller`]); a subagent reports
//!    its unresolved questions in its final result instead.
//! 3. **Canonical answers** — the browser's batch is validated against the pending
//!    questions and normalized to one answer per question, in order, serialized as
//!    the compact `{"answers":[…]}` tool result.
//! 4. **One pending question per session** — a second concurrent ask is refused
//!    rather than silently replacing the first.

mod error;
mod tool;
mod types;
mod validate;

pub use error::UserQuestionError;
pub use tool::{
    ASK_USER_QUESTION_TOOL_NAME, AnswerReceiver, UserQuestionAsker, UserQuestionAskerResolver,
    ask_user_question_tool, parameter_schema, tool_description, user_question_tools,
};
pub use types::{
    AnswerPayload, UserAnswer, UserQuestion, UserQuestionIntent, UserQuestionOption, answer_result,
};
pub use validate::{PLAN_REVIEW_INTENT, validate_answers, validate_questions};

/// The recommended-option suffix the model is told to append (spec §3.1), exposed
/// so the browser's "recommended" highlight and the tool description cannot drift.
pub const RECOMMENDED_SUFFIX: &str = " (Recommended)";

/// Whether `label` is the recommended choice, by the spec's label-suffix convention.
pub fn is_recommended(label: &str) -> bool {
    label.trim_end().ends_with(RECOMMENDED_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recommended_convention_is_detected_from_the_label_suffix() {
        assert!(is_recommended("Staging (Recommended)"));
        assert!(is_recommended("Staging (Recommended) "));
        assert!(!is_recommended("Recommended staging"));
        assert!(!is_recommended("Production"));
    }

    #[test]
    fn the_crate_reexports_one_name_per_concept() {
        // Compile-time check that the crate's public surface is where the layering
        // expects it (the tool crate, the session, and the front end's payloads).
        let _: fn() -> serde_json::Value = parameter_schema;
        let _: fn() -> String = tool_description;
        let _: fn(&serde_json::Value) -> Result<Vec<UserQuestion>, UserQuestionError> = validate_questions;
    }
}
