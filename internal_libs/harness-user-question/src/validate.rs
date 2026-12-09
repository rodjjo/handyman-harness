//! Validation for both halves of the protocol.
//!
//! [`validate_questions`] turns the model's raw tool arguments into typed
//! questions, enforcing the spec's table (non-empty batch, required non-empty
//! `id`/`question`/option `label`, unique ids and labels, well-formed `intent`).
//! [`validate_answers`] runs the *other* way: the browser's submitted batch is
//! checked against the pending questions and normalized so the tool result always
//! answers every question exactly once, in order.

use std::collections::HashSet;

use serde_json::Value;

use crate::error::UserQuestionError;
use crate::types::{UserAnswer, UserQuestion, UserQuestionIntent, UserQuestionOption};

/// The one intent kind the harness validates structurally and the browser
/// specializes into a dedicated approval card (spec §2.3).
pub const PLAN_REVIEW_INTENT: &str = "plan-review";

/// Parse and validate the `ask_user_question` arguments into typed questions.
///
/// Unknown *fields* are ignored (the spec declares `additionalProperties: true`,
/// so a newer model may send extension attributes); unknown *values* for a known
/// field are rejected with [`UserQuestionError::Schema`].
pub fn validate_questions(args: &Value) -> Result<Vec<UserQuestion>, UserQuestionError> {
    let object = args
        .as_object()
        .ok_or_else(|| UserQuestionError::Schema("arguments must be an object".to_string()))?;
    if let Some(extra) = object.keys().find(|key| key.as_str() != "questions") {
        return Err(UserQuestionError::Schema(format!("unexpected property `{extra}`")));
    }
    let raw = object
        .get("questions")
        .ok_or_else(|| UserQuestionError::Schema("missing required property `questions`".to_string()))?;
    let items = raw
        .as_array()
        .ok_or_else(|| UserQuestionError::Schema("`questions` must be an array".to_string()))?;
    if items.is_empty() {
        return Err(UserQuestionError::EmptyQuestions);
    }

    let mut questions: Vec<UserQuestion> = Vec::with_capacity(items.len());
    let mut seen_ids: HashSet<String> = HashSet::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let entry = item
            .as_object()
            .ok_or_else(|| UserQuestionError::Schema(format!("`questions[{index}]` must be an object")))?;

        let id = required_text(entry.get("id"), &format!("questions[{index}].id"))?;
        if !seen_ids.insert(id.clone()) {
            return Err(UserQuestionError::Schema(format!("`questions[{index}].id` is duplicated: `{id}`")));
        }
        let question = required_text(entry.get("question"), &format!("questions[{index}].question"))?;
        let header = optional_text(entry.get("header"), &format!("questions[{index}].header"))?;
        let detail = optional_text(entry.get("detail"), &format!("questions[{index}].detail"))?;
        let options = validate_options(entry.get("options"), index)?;
        let multi_select = match entry.get("multi_select") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(UserQuestionError::Schema(format!("`questions[{index}].multi_select` must be a boolean")));
            }
        };
        let intent = validate_intent(entry.get("intent"), index)?;

        if let Some(intent) = &intent {
            if !options.iter().any(|option| option.label == intent.approve) {
                return Err(UserQuestionError::BadIntent {
                    id: id.clone(),
                    kind: intent.kind.clone(),
                    reason: format!("whose approve label \"{}\" names none of its options", intent.approve),
                });
            }
            // A plan review without the plan has nothing to show the user.
            if intent.kind == PLAN_REVIEW_INTENT && detail.is_none() {
                return Err(UserQuestionError::BadIntent {
                    id: id.clone(),
                    kind: intent.kind.clone(),
                    reason: "which requires a non-empty `detail` carrying the plan to review".to_string(),
                });
            }
        }

        questions.push(UserQuestion { id, question, header, options, multi_select, detail, intent });
    }
    Ok(questions)
}

/// Validate the browser's submitted answers against the pending questions and
/// normalize them: the result has exactly one answer per question, in the
/// question order, so the model always sees a complete batch.
///
/// A question the browser omitted is treated as skipped (an empty selection).
pub fn validate_answers(questions: &[UserQuestion], answers: Vec<UserAnswer>) -> Result<Vec<UserAnswer>, UserQuestionError> {
    let mut submitted: Vec<Option<UserAnswer>> = vec![None; questions.len()];
    for answer in answers {
        let index = questions
            .iter()
            .position(|question| question.id == answer.id)
            .ok_or_else(|| UserQuestionError::BadAnswers(format!("unknown question id `{}`", answer.id)))?;
        if submitted[index].is_some() {
            return Err(UserQuestionError::BadAnswers(format!("duplicate answer for question `{}`", answer.id)));
        }
        let question = &questions[index];
        for label in &answer.selected {
            if !question.options.iter().any(|option| option.label == *label) {
                return Err(UserQuestionError::BadAnswers(format!(
                    "answer for `{}` selects \"{label}\", which is not one of its options",
                    question.id
                )));
            }
        }
        if !question.multi_select && answer.selected.len() > 1 {
            return Err(UserQuestionError::BadAnswers(format!(
                "answer for `{}` selects {} options but the question is not multi_select",
                question.id,
                answer.selected.len()
            )));
        }
        let custom = answer.custom.map(|text| text.trim().to_string()).filter(|text| !text.is_empty());
        submitted[index] = Some(UserAnswer { id: question.id.clone(), selected: answer.selected, custom });
    }
    Ok(questions
        .iter()
        .enumerate()
        .map(|(index, question)| submitted[index].take().unwrap_or_else(|| UserAnswer::skipped(question.id.clone())))
        .collect())
}

/// Validate one question's `options` array (absent/empty means open-ended).
fn validate_options(raw: Option<&Value>, index: usize) -> Result<Vec<UserQuestionOption>, UserQuestionError> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let items = raw
        .as_array()
        .ok_or_else(|| UserQuestionError::Schema(format!("`questions[{index}].options` must be an array")))?;
    let mut options: Vec<UserQuestionOption> = Vec::with_capacity(items.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(items.len());
    for (option_index, item) in items.iter().enumerate() {
        let entry = item.as_object().ok_or_else(|| {
            UserQuestionError::Schema(format!("`questions[{index}].options[{option_index}]` must be an object"))
        })?;
        let label = required_text(entry.get("label"), &format!("questions[{index}].options[{option_index}].label"))?;
        if !seen.insert(label.clone()) {
            // The label *is* the answer representation, so duplicates would make the
            // submitted answer ambiguous.
            return Err(UserQuestionError::Schema(format!(
                "`questions[{index}].options[{option_index}].label` is duplicated: `{label}`"
            )));
        }
        let description = optional_text(
            entry.get("description"),
            &format!("questions[{index}].options[{option_index}].description"),
        )?;
        options.push(UserQuestionOption { label, description });
    }
    Ok(options)
}

/// Validate one question's `intent` object.
fn validate_intent(raw: Option<&Value>, index: usize) -> Result<Option<UserQuestionIntent>, UserQuestionError> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let entry = raw
        .as_object()
        .ok_or_else(|| UserQuestionError::Schema(format!("`questions[{index}].intent` must be an object")))?;
    let kind = required_text(entry.get("kind"), &format!("questions[{index}].intent.kind"))?;
    let approve = required_text(entry.get("approve"), &format!("questions[{index}].intent.approve"))?;
    Ok(Some(UserQuestionIntent { kind, approve }))
}

/// A required, non-empty (after trimming) string field.
fn required_text(raw: Option<&Value>, path: &str) -> Result<String, UserQuestionError> {
    raw.and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| UserQuestionError::Schema(format!("`{path}` must be a non-empty string")))
}

/// An optional string field: absent, `null`, or blank all mean "not supplied".
fn optional_text(raw: Option<&Value>, path: &str) -> Result<Option<String>, UserQuestionError> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_string()).filter(|text| !text.is_empty())),
        Some(_) => Err(UserQuestionError::Schema(format!("`{path}` must be a string"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_questions() -> Value {
        serde_json::json!({
            "questions": [
                {
                    "id": "deploy_env",
                    "header": " Deployment ",
                    "question": "Select the target environment:",
                    "options": [
                        { "label": "Staging (Recommended)", "description": "Test before production" },
                        { "label": "Production" }
                    ]
                },
                {
                    "id": "domain-name",
                    "question": "Enter the custom domain."
                }
            ]
        })
    }

    // --- questions -----------------------------------------------------------

    #[test]
    fn accepts_a_batch_and_trims_the_scalar_text() {
        let questions = validate_questions(&two_questions()).expect("valid batch");
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].header.as_deref(), Some("Deployment"));
        assert_eq!(questions[0].options.len(), 2);
        assert_eq!(questions[0].options[1].description, None);
        assert!(!questions[0].multi_select);
        assert!(questions[1].options.is_empty(), "open-ended");
    }

    #[test]
    fn an_empty_batch_is_the_specs_own_error() {
        let err = validate_questions(&serde_json::json!({ "questions": [] })).expect_err("empty");
        assert_eq!(err, UserQuestionError::EmptyQuestions);
        assert_eq!(err.message(), "ask_user_question requires at least one question");
    }

    #[test]
    fn the_schema_shape_is_enforced() {
        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "questions": "nope" }),
            serde_json::json!({ "questions": [42] }),
            serde_json::json!({ "questions": [{ "question": "no id" }] }),
            serde_json::json!({ "questions": [{ "id": "   ", "question": "blank id" }] }),
            serde_json::json!({ "questions": [{ "id": "a" }] }),
            serde_json::json!({ "questions": [{ "id": "a", "question": "  " }] }),
            serde_json::json!({ "questions": [{ "id": "a", "question": "q", "header": 7 }] }),
            serde_json::json!({ "questions": [{ "id": "a", "question": "q", "multi_select": "yes" }] }),
            serde_json::json!({ "questions": [{ "id": "a", "question": "q", "options": {} }] }),
            serde_json::json!({ "questions": [{ "id": "a", "question": "q", "options": [{ "description": "x" }] }] }),
            serde_json::json!({ "questions": [{ "id": "a", "question": "q", "options": [{ "label": " " }] }] }),
            serde_json::json!({ "questions": [{ "id": "a", "question": "q", "intent": { "kind": "plan-review" } }] }),
            serde_json::json!({ "questions": [], "extra": true }),
        ] {
            let err = validate_questions(&bad).expect_err("must be rejected");
            assert_eq!(err.code(), "SCHEMA", "{bad} -> {err}");
        }
    }

    #[test]
    fn duplicate_ids_and_option_labels_are_rejected() {
        let dup_id = validate_questions(&serde_json::json!({ "questions": [
            { "id": "a", "question": "one" },
            { "id": " a ", "question": "two" }
        ] }))
        .expect_err("duplicate id");
        assert_eq!(dup_id.code(), "SCHEMA");
        assert!(dup_id.message().contains("duplicated"), "{dup_id}");

        let dup_label = validate_questions(&serde_json::json!({ "questions": [{
            "id": "a", "question": "one",
            "options": [{ "label": "Same" }, { "label": "Same" }]
        }] }))
        .expect_err("duplicate label");
        assert!(dup_label.message().contains("duplicated"), "{dup_label}");
    }

    #[test]
    fn unknown_question_fields_are_ignored_but_unknown_values_are_not() {
        let questions = validate_questions(&serde_json::json!({ "questions": [{
            "id": "a", "question": "q", "future_hint": { "anything": true }
        }] }))
        .expect("unknown fields are forward-compatible");
        assert_eq!(questions.len(), 1);
    }

    // --- intents -------------------------------------------------------------

    #[test]
    fn a_plan_review_needs_detail_and_a_matching_approve_label() {
        let base = serde_json::json!({
            "id": "plan-approval",
            "question": "Do you approve the plan?",
            "options": [{ "label": "Approve Plan (Recommended)" }, { "label": "Revise Plan" }],
            "detail": "# The plan\n1. do the thing"
        });
        let mut good = base.clone();
        good["intent"] = serde_json::json!({ "kind": "plan-review", "approve": "Approve Plan (Recommended)" });
        let questions = validate_questions(&serde_json::json!({ "questions": [good] })).expect("valid plan review");
        assert_eq!(questions[0].intent.as_ref().unwrap().kind, "plan-review");

        let mut mismatched = base.clone();
        mismatched["intent"] = serde_json::json!({ "kind": "plan-review", "approve": "Ship it" });
        let err = validate_questions(&serde_json::json!({ "questions": [mismatched] })).expect_err("bad approve");
        assert_eq!(err.code(), "BAD_INTENT");
        assert_eq!(
            err.message(),
            "question plan-approval declares intent plan-review whose approve label \"Ship it\" names none of its options"
        );

        let mut no_detail = base.clone();
        no_detail["detail"] = serde_json::json!("   ");
        no_detail["intent"] = serde_json::json!({ "kind": "plan-review", "approve": "Approve Plan (Recommended)" });
        let err = validate_questions(&serde_json::json!({ "questions": [no_detail] })).expect_err("missing detail");
        assert_eq!(err.code(), "BAD_INTENT");
        assert!(err.message().contains("requires a non-empty `detail`"), "{err}");
    }

    // --- answers -------------------------------------------------------------

    #[test]
    fn answers_are_normalized_to_one_per_question_in_order() {
        let questions = validate_questions(&two_questions()).unwrap();
        let answers = validate_answers(
            &questions,
            vec![UserAnswer { id: "domain-name".into(), selected: Vec::new(), custom: Some("  api.example.com  ".into()) }],
        )
        .expect("valid answers");
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0], UserAnswer::skipped("deploy_env"), "an omitted question is skipped");
        assert_eq!(answers[1].custom.as_deref(), Some("api.example.com"), "custom text is trimmed");
    }

    #[test]
    fn answers_must_match_the_pending_questions() {
        let questions = validate_questions(&two_questions()).unwrap();

        let unknown = validate_answers(
            &questions,
            vec![UserAnswer { id: "nope".into(), selected: Vec::new(), custom: None }],
        )
        .expect_err("unknown id");
        assert_eq!(unknown.code(), "BAD_ANSWERS");
        assert!(unknown.message().contains("unknown question id `nope`"), "{unknown}");

        let duplicate = validate_answers(
            &questions,
            vec![
                UserAnswer::skipped("deploy_env"),
                UserAnswer::skipped("deploy_env"),
            ],
        )
        .expect_err("duplicate");
        assert!(duplicate.message().contains("duplicate answer"), "{duplicate}");

        let bad_label = validate_answers(
            &questions,
            vec![UserAnswer { id: "deploy_env".into(), selected: vec!["Nowhere".into()], custom: None }],
        )
        .expect_err("unknown label");
        assert!(bad_label.message().contains("not one of its options"), "{bad_label}");

        let too_many = validate_answers(
            &questions,
            vec![UserAnswer {
                id: "deploy_env".into(),
                selected: vec!["Staging (Recommended)".into(), "Production".into()],
                custom: None,
            }],
        )
        .expect_err("single-select with two labels");
        assert!(too_many.message().contains("not multi_select"), "{too_many}");
    }

    #[test]
    fn a_multi_select_answer_keeps_the_labels_and_the_custom_note() {
        let questions = validate_questions(&serde_json::json!({ "questions": [{
            "id": "features", "question": "Which features?", "multi_select": true,
            "options": [{ "label": "Docs" }, { "label": "Metrics" }]
        }] }))
        .unwrap();
        let answers = validate_answers(
            &questions,
            vec![UserAnswer {
                id: "features".into(),
                selected: vec!["Docs".into(), "Metrics".into()],
                custom: Some("port 9100".into()),
            }],
        )
        .unwrap();
        assert_eq!(answers[0].selected, vec!["Docs", "Metrics"]);
        assert_eq!(answers[0].custom.as_deref(), Some("port 9100"));
    }
}
