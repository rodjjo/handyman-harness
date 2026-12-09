//! The tool's error taxonomy (spec §7) plus the one deliberate extension this
//! deployment needs.
//!
//! Each variant carries the exact model-facing message and a stable code for logs
//! and tests. The message text is the spec's, with the `Error: ` prefix dropped
//! because [`ToolError`] already frames it (`Error running tool 'ask_user_question':
//! [CODE] …`), matching the harness's other tools.

use harness_client::tools::ToolError;

use crate::ASK_USER_QUESTION_TOOL_NAME;

/// Errors `ask_user_question` can fail with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserQuestionError {
    /// The call carried no questions at all.
    EmptyQuestions,
    /// A question declared an `intent` that cannot be satisfied by its options
    /// (an `approve` label naming none of them, or a `plan-review` without detail).
    /// `reason` completes the sentence `question <id> declares intent <kind> …`.
    BadIntent { id: String, kind: String, reason: String },
    /// The caller is not a live session-scoped agent turn.
    CallerNotLive,
    /// A subagent owned by another live agent tried to prompt the user.
    DelegatedCaller,
    /// The model may not ask questions in this session (the user switched it off).
    QuestionsDisabled,
    /// Another question from this session is already awaiting the user.
    AlreadyPending,
    /// No browser is connected to answer.
    NoProvider,
    /// The turn was aborted (the user pressed Stop Generation) while waiting.
    AskAborted,
    /// The user dismissed the prompt ("Chat about it").
    AskCancelled,
    /// A submitted answer batch did not match the pending questions.
    BadAnswers(String),
    /// The tool arguments did not match the schema.
    Schema(String),
}

impl UserQuestionError {
    /// The stable error code from the spec's taxonomy (plus this deployment's
    /// extensions).
    pub fn code(&self) -> &'static str {
        match self {
            UserQuestionError::EmptyQuestions => "EMPTY_QUESTIONS",
            UserQuestionError::BadIntent { .. } => "BAD_INTENT",
            UserQuestionError::CallerNotLive => "CALLER_NOT_LIVE",
            UserQuestionError::DelegatedCaller => "DELEGATED_CALLER",
            UserQuestionError::QuestionsDisabled => "QUESTIONS_DISABLED",
            UserQuestionError::AlreadyPending => "ALREADY_PENDING",
            UserQuestionError::NoProvider => "NO_PROVIDER",
            UserQuestionError::AskAborted => "ASK_ABORTED",
            UserQuestionError::AskCancelled => "ASK_CANCELLED",
            UserQuestionError::BadAnswers(_) => "BAD_ANSWERS",
            UserQuestionError::Schema(_) => "SCHEMA",
        }
    }

    /// The exact, model-facing message.
    pub fn message(&self) -> String {
        match self {
            UserQuestionError::EmptyQuestions => "ask_user_question requires at least one question".to_string(),
            UserQuestionError::BadIntent { id, kind, reason } => {
                format!("question {id} declares intent {kind} {reason}")
            }
            UserQuestionError::CallerNotLive => "human interaction requires the exact live calling agent when an agent is supplied".to_string(),
            UserQuestionError::DelegatedCaller => "human interaction is unavailable while the calling agent is owned by another live agent; include the unresolved question or decision in the child agent's final result".to_string(),
            UserQuestionError::QuestionsDisabled => "the user turned questions off for this session; proceed with your best judgement or state your assumption in the reply".to_string(),
            UserQuestionError::AlreadyPending => "another question is already awaiting the user; ask every question in a single call".to_string(),
            UserQuestionError::NoProvider => "no user-questions answerer accepted the request".to_string(),
            UserQuestionError::AskAborted => "ask_user_question was aborted before the user answered".to_string(),
            UserQuestionError::AskCancelled => "the user cancelled ask_user_question".to_string(),
            UserQuestionError::BadAnswers(detail) => format!("invalid user-question answers: {detail}"),
            UserQuestionError::Schema(detail) => format!("invalid ask_user_question arguments: {detail}"),
        }
    }

    /// As a [`ToolError`] carrying the taxonomy code and the model-facing message.
    pub fn into_tool_error(self) -> ToolError {
        ToolError::new(ASK_USER_QUESTION_TOOL_NAME, format!("[{}] {}", self.code(), self.message()))
    }
}

impl std::fmt::Display for UserQuestionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for UserQuestionError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_carries_a_stable_code_and_a_spec_message() {
        let cases: [(UserQuestionError, &str, &str); 8] = [
            (UserQuestionError::EmptyQuestions, "EMPTY_QUESTIONS", "requires at least one question"),
            (UserQuestionError::CallerNotLive, "CALLER_NOT_LIVE", "requires the exact live calling agent"),
            (UserQuestionError::DelegatedCaller, "DELEGATED_CALLER", "owned by another live agent"),
            (UserQuestionError::NoProvider, "NO_PROVIDER", "no user-questions answerer accepted the request"),
            (UserQuestionError::AskAborted, "ASK_ABORTED", "was aborted before the user answered"),
            (UserQuestionError::AskCancelled, "ASK_CANCELLED", "the user cancelled ask_user_question"),
            (UserQuestionError::QuestionsDisabled, "QUESTIONS_DISABLED", "turned questions off"),
            (UserQuestionError::AlreadyPending, "ALREADY_PENDING", "already awaiting the user"),
        ];
        for (err, code, needle) in cases {
            assert_eq!(err.code(), code);
            assert!(err.message().contains(needle), "{err}");
        }
    }

    #[test]
    fn a_bad_intent_names_the_question_kind_and_label() {
        let err = UserQuestionError::BadIntent {
            id: "plan".into(),
            kind: "plan-review".into(),
            reason: "whose approve label \"Ship it\" names none of its options".into(),
        };
        assert_eq!(err.code(), "BAD_INTENT");
        assert!(err.message().contains("question plan declares intent plan-review"));
        assert!(err.message().contains("\"Ship it\" names none of its options"));
    }

    #[test]
    fn a_tool_error_frames_the_code_and_message() {
        let tool_error = UserQuestionError::AskCancelled.into_tool_error();
        assert_eq!(tool_error.tool, ASK_USER_QUESTION_TOOL_NAME);
        assert!(tool_error.as_content().contains("[ASK_CANCELLED]"), "{tool_error}");
        assert!(tool_error.as_content().contains("the user cancelled ask_user_question"));
    }
}
