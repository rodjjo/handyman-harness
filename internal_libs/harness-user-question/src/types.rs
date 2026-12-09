//! The question / answer protocol types.
//!
//! These cross every boundary of the feature: the model composes questions from
//! the tool schema (parsed into [`UserQuestion`]), the harness pushes them to the
//! browser (serialized), the browser submits [`UserAnswer`]s back, and the harness
//! packages them as the compact `{"answers":[…]}` tool result the model reads.
//!
//! The types are therefore plain data with serde as the only behaviour, so the
//! tool crate, the session, and the front end all agree on one shape.

use serde::{Deserialize, Serialize};

/// One selectable choice of a [`UserQuestion`].
///
/// `description` is an optional explanatory subtitle the browser renders below
/// the label; it is never part of the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestionOption {
    /// The button/chip label shown to the user **and** echoed back in the answer,
    /// so it is the option's identity (labels must be unique within a question).
    pub label: String,
    /// An optional one-line explanation of the tradeoff or impact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A semantic interaction template declared by a question (spec §2.3).
///
/// `kind` names the template — `plan-review` is the one the browser specializes —
/// and `approve` names the option label that means "yes" for it. The answer
/// protocol is unchanged: approving simply answers with that label selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestionIntent {
    /// The template name, e.g. `plan-review`.
    pub kind: String,
    /// The [`UserQuestionOption::label`] the browser's primary action submits.
    pub approve: String,
}

/// One question in an `ask_user_question` call.
///
/// `options` empty means **open-ended**: the browser renders a focused text input
/// and the answer carries only `custom` (spec §3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestion {
    /// Stable caller-defined id, echoed in the answer (batch correlation).
    pub id: String,
    /// The question text shown to the user.
    pub question: String,
    /// An optional short badge rendered above the question (e.g. `Confirm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// The selectable choices; empty means a free-form answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<UserQuestionOption>,
    /// Whether several options may be selected at once (checkbox vs radio).
    #[serde(default)]
    pub multi_select: bool,
    /// Optional long-form context (a plan, a diff) for the browser's scrollable body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional presentation intent (e.g. the `plan-review` card).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<UserQuestionIntent>,
}

/// One answer to one [`UserQuestion`], correlated by [`UserQuestion::id`].
///
/// `selected` carries the chosen option labels (empty for a free-form or skipped
/// answer); `custom` carries free text. In a single-select question the two are
/// mutually exclusive — typing custom text deselects the chips — while in a
/// multi-select question custom text supplements them (spec §3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAnswer {
    /// The id of the question being answered.
    pub id: String,
    /// The chosen option labels, in the order they were submitted.
    #[serde(default)]
    pub selected: Vec<String>,
    /// Free-form answer text, when the user typed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
}

impl UserAnswer {
    /// A skipped (or unanswered) question: nothing selected, no custom text.
    pub fn skipped(id: impl Into<String>) -> Self {
        UserAnswer { id: id.into(), selected: Vec::new(), custom: None }
    }

    /// Whether this answer carries nothing at all.
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty() && self.custom.as_deref().map(str::trim).unwrap_or("").is_empty()
    }
}

/// The canonical tool-result payload: `{"answers":[…]}` (spec §4.3).
///
/// This is serialized *compact* and becomes the content of the standard OpenAI
/// `role: "tool"` message that resumes the turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerPayload {
    /// One answer per question, in the order the questions were asked.
    pub answers: Vec<UserAnswer>,
}

impl AnswerPayload {
    /// Wrap `answers`.
    pub fn new(answers: Vec<UserAnswer>) -> Self {
        AnswerPayload { answers }
    }

    /// The compact JSON string the model reads as the tool result.
    ///
    /// Keys are ordered so the payload is stable across runs (which keeps tests
    /// and logs diffable): a question's own fields, then `custom` last.
    pub fn to_compact_json(&self) -> String {
        serde_json::to_string(self).expect("an answer payload always serializes")
    }
}

/// Serialize answers as the compact `{"answers":[…]}` tool result.
pub fn answer_result(answers: Vec<UserAnswer>) -> String {
    AnswerPayload::new(answers).to_compact_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_serializes_compactly_with_selected_but_no_empty_custom() {
        let payload = AnswerPayload::new(vec![
            UserAnswer { id: "deploy_env".into(), selected: vec!["Staging (Recommended)".into()], custom: None },
            UserAnswer { id: "domain-name".into(), selected: Vec::new(), custom: Some("api.example.com".into()) },
        ]);
        assert_eq!(
            payload.to_compact_json(),
            r#"{"answers":[{"id":"deploy_env","selected":["Staging (Recommended)"]},{"id":"domain-name","selected":[],"custom":"api.example.com"}]}"#
        );
    }

    #[test]
    fn a_skipped_answer_is_an_empty_selection() {
        let answer = UserAnswer::skipped("q1");
        assert!(answer.is_empty());
        assert_eq!(
            answer_result(vec![answer]),
            r#"{"answers":[{"id":"q1","selected":[]}]}"#
        );
    }

    #[test]
    fn a_question_round_trips_with_every_optional_seam() {
        let question = UserQuestion {
            id: "plan-approval".into(),
            question: "Do you approve the plan?".into(),
            header: Some("Plan".into()),
            options: vec![
                UserQuestionOption { label: "Approve Plan (Recommended)".into(), description: None },
                UserQuestionOption { label: "Revise Plan".into(), description: Some("Send feedback".into()) },
            ],
            multi_select: false,
            detail: Some("# The plan".into()),
            intent: Some(UserQuestionIntent { kind: "plan-review".into(), approve: "Approve Plan (Recommended)".into() }),
        };
        let json = serde_json::to_value(&question).unwrap();
        assert_eq!(json["multi_select"], false);
        assert_eq!(json["intent"]["kind"], "plan-review");
        assert_eq!(json["options"][1]["description"], "Send feedback");
        let back: UserQuestion = serde_json::from_value(json).unwrap();
        assert_eq!(back, question);
    }

    #[test]
    fn an_open_ended_question_omits_options_and_intent() {
        let question = UserQuestion {
            id: "domain-name".into(),
            question: "Enter the domain".into(),
            header: None,
            options: Vec::new(),
            multi_select: false,
            detail: None,
            intent: None,
        };
        let json = serde_json::to_value(&question).unwrap();
        assert!(json.get("options").is_none(), "{json}");
        assert!(json.get("header").is_none(), "{json}");
        assert!(json.get("detail").is_none(), "{json}");
        assert!(json.get("intent").is_none(), "{json}");
    }
}
