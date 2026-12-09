//! Repair of model-authored tool-call arguments.
//!
//! ## Why this exists
//!
//! An OpenAI-compatible server validates the `arguments` string of every assistant
//! `tool_calls` entry **on the way in**. llama.cpp's `func_args_not_string` workaround is the
//! sharp edge: it `json::parse`s each `arguments` string and throws when that fails, which the
//! server turns into an HTTP 500 for the *whole request*:
//!
//! ```text
//! {"error":{"code":500,"message":"Failed to parse tool call arguments as JSON: …"}}
//! ```
//!
//! On the streamed path llama.cpp does not validate while the model writes, so a model that gets
//! the escaping wrong — typically by wrapping a shell command in quotes and leaving the closing
//! quote off, or by putting a raw newline after a trailing backslash — delivers malformed
//! `arguments` to the harness. Storing that string poisons the conversation: every later request
//! re-sends it, the server rejects it again, and the session is bricked ("the model keeps sending
//! it and the task breaks").
//!
//! Repairing the string at both ends of its life breaks the loop:
//!
//! - **When it is accepted** (`harness-core` stores it): the transcript never carries malformed
//!   JSON, and the tool executes the model's real intent when it can be recovered.
//! - **When it is sent** (every client request): a session whose log already holds a malformed
//!   string heals on its next turn instead of failing forever.
//!
//! Repairing alone is not enough, though: a silently corrected call teaches the model nothing, so
//! it writes the same broken JSON on the next call ("it will create the wrong command again and
//! again"). The model is therefore **told**, in the tool result it reads back — a repaired call's
//! result carries [`REPAIRED_ARGUMENTS_NOTICE`], and an unrepairable call is refused with
//! [`unrepairable_arguments_error`] instead of being run.
//!
//! ## What a repair is allowed to do
//!
//! Only string-escaping defects are repaired: raw control characters inside a string and a
//! backslash that is not followed by a legal JSON escape. The repair never *invents structure* —
//! it will not add a closing quote or brace to a truncated payload — because auto-closing a
//! half-written command and running it could do real damage. A payload that cannot be made a
//! valid object without adding structure is refused rather than guessed at. The conversation
//! stays valid either way, which is the property that matters.

use crate::api::{Message, ToolCall};
use serde_json::Value;

/// The object substituted for arguments that cannot be repaired. A refused call still needs a
/// *valid* wire shape, and every tool reports an empty object as missing arguments — but see
/// [`unrepairable_arguments_error`]: the model is told what actually went wrong instead of being
/// left to guess from a bare "missing parameter".
pub const EMPTY_ARGUMENTS: &str = "{}";

/// The note appended to the tool result of a call whose arguments were **repaired**.
///
/// Repairing silently would leave the model believing its output was fine, and it would write the
/// same broken JSON on the next call. The result it reads back therefore says, once, that its
/// arguments were malformed and how to write them correctly.
pub const REPAIRED_ARGUMENTS_NOTICE: &str = "\n\n[harness] This call's arguments were not valid JSON; the harness repaired their string escaping before running it. Write argument string values verbatim — do not wrap a shell command in quotes and do not put raw newlines inside a JSON string.";

/// The tool result a call gets **instead of running** when its arguments cannot be repaired.
///
/// The call is refused (a half-written command must not execute) and the model is told exactly
/// what was wrong and how to re-issue it, so it corrects course rather than repeating the
/// malformed output. Wording follows the harness's other tool errors, so the model reads it as a
/// failed call like any other.
pub fn unrepairable_arguments_error(tool: &str) -> String {
    format!(
        "Error running tool '{tool}': the tool call's arguments were not valid JSON and could not be repaired, so the call was not run. Re-issue it with valid JSON arguments — write argument string values verbatim: do not wrap a shell command in quotes and do not put raw newlines inside a JSON string."
    )
}

/// What normalizing one call's arguments did, so the caller can tell the model about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgumentsOutcome {
    /// Already a JSON object; left byte-for-byte alone.
    Valid,
    /// Was not valid JSON, but an escaping defect was repaired; the call is safe to run.
    Repaired,
    /// Was not valid JSON and could not be repaired without inventing structure; replaced with
    /// [`EMPTY_ARGUMENTS`] and refused.
    Emptied,
}

impl ArgumentsOutcome {
    /// Whether the model got its arguments wrong (a [`Repaired`](Self::Repaired) or
    /// [`Emptied`](Self::Emptied) outcome).
    pub fn is_malformed(self) -> bool {
        !matches!(self, Self::Valid)
    }
}

/// Classify one arguments string without changing it.
pub fn classify_arguments(raw: &str) -> ArgumentsOutcome {
    if is_valid_object(raw) {
        return ArgumentsOutcome::Valid;
    }
    match repair_tool_call_arguments(raw) {
        Some(_) => ArgumentsOutcome::Repaired,
        None => ArgumentsOutcome::Emptied,
    }
}

/// Whether `raw` is already a JSON object — the only shape a tool's arguments may have.
pub fn is_valid_object(raw: &str) -> bool {
    parse_object(raw).is_some()
}

/// Parse `raw` as a JSON object, or as a JSON *string* whose contents are the object's text
/// (a model occasionally double-encodes the arguments; that is unambiguous, so it is unwrapped).
fn parse_object(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(_)) => Some(trimmed.to_string()),
        Ok(Value::String(inner)) => {
            let inner = inner.trim().to_string();
            match serde_json::from_str::<Value>(&inner) {
                Ok(Value::Object(_)) => Some(inner),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Repair a model-authored arguments string, or `None` when it cannot be made a valid object
/// without inventing structure.
///
/// Returns the arguments text to use: the input itself when it is already valid, the unwrapped
/// inner object when the model double-encoded it, or an escaping-corrected copy when only the
/// string escaping was wrong.
pub fn repair_tool_call_arguments(raw: &str) -> Option<String> {
    if let Some(valid) = parse_object(raw) {
        return Some(valid);
    }
    let escaped = escape_invalid_strings(raw.trim());
    if escaped != raw.trim() && is_valid_object(&escaped) {
        return Some(escaped);
    }
    None
}

/// The arguments string to store and send for one call: the model's own when it is useful, or
/// [`EMPTY_ARGUMENTS`] when it cannot be salvaged. Never returns malformed JSON.
pub fn sanitize_tool_call_arguments(raw: &str) -> String {
    repair_tool_call_arguments(raw).unwrap_or_else(|| EMPTY_ARGUMENTS.to_string())
}

/// Make every call in `calls` carry valid JSON arguments, returning one [`ArgumentsOutcome`] per
/// call in the same order.
///
/// The outcomes are what lets the caller *tell the model* about a malformed call: a repaired call
/// still runs, an emptied one is refused, and either way the model learns (see
/// [`REPAIRED_ARGUMENTS_NOTICE`] and [`unrepairable_arguments_error`]) instead of repeating the
/// same mistake.
pub fn normalize_tool_calls(calls: &mut [ToolCall]) -> Vec<ArgumentsOutcome> {
    calls
        .iter_mut()
        .map(|call| {
            let outcome = classify_arguments(&call.function.arguments);
            if outcome.is_malformed() {
                call.function.arguments = sanitize_tool_call_arguments(&call.function.arguments);
            }
            outcome
        })
        .collect()
}

/// [`normalize_tool_calls`] over every assistant message in a request. Returns how many calls
/// were malformed.
///
/// This is the healing path: it runs on the messages about to be sent, so a conversation whose
/// log already contains a malformed call recovers on its next turn.
pub fn normalize_messages(messages: &mut [Message]) -> usize {
    messages
        .iter_mut()
        .filter_map(|message| message.tool_calls.as_mut())
        .map(|calls| normalize_tool_calls(calls).iter().filter(|outcome| outcome.is_malformed()).count())
        .sum()
}

/// The result recorded for a tool call the transcript never finished.
///
/// The wording is for the **model**: it has to know the call did not complete, rather than read a
/// fabricated success and carry on as if it had.
pub const UNFINISHED_TOOL_RESULT: &str =
    "[the harness restarted before this tool call finished; its result is unknown]";

/// Give every assistant `tool_calls` message the `tool` results it must be followed by.
///
/// An OpenAI-compatible provider rejects a request whose assistant `tool_calls` are not answered by
/// a `tool` message for **every** `tool_call_id` — a strict one says so verbatim:
///
/// ```text
/// 400 An assistant message with 'tool_calls' must be followed by tool messages responding to each
/// 'tool_call_id'. (insufficient tool messages following tool_calls message)
/// ```
///
/// A restart (or a Stop, or a crash) can leave exactly that in the log: the assistant node is
/// persisted when its stream finishes, and the result only when the tool returns. Without this
/// repair the session is bricked by a fault that happened once — every later request is refused for
/// the same missing result, which is how a workspace came back from a restart and could never be
/// continued.
///
/// A missing result is inserted directly after the ones that *are* there, so pairing is restored
/// without disturbing the order of anything else. Returns how many were added.
pub fn pair_tool_calls(messages: &mut Vec<Message>) -> usize {
    let mut added = 0;
    let mut index = 0;
    while index < messages.len() {
        let calls: Vec<String> = match messages[index].tool_calls.as_ref() {
            Some(calls) if !calls.is_empty() => calls.iter().map(|call| call.id.clone()).collect(),
            _ => {
                index += 1;
                continue;
            }
        };
        // The `tool` messages that answer this assistant message: the run directly after it.
        let mut end = index + 1;
        let mut answered: Vec<String> = Vec::new();
        while end < messages.len() && messages[end].role == "tool" {
            if let Some(id) = messages[end].tool_call_id.clone() {
                answered.push(id);
            }
            end += 1;
        }
        let missing: Vec<String> = calls.into_iter().filter(|id| !answered.contains(id)).collect();
        for (offset, id) in missing.iter().enumerate() {
            messages.insert(end + offset, Message::tool_result(id, UNFINISHED_TOOL_RESULT));
        }
        added += missing.len();
        index = end + missing.len();
    }
    added
}

/// Correct the string-escaping defects the model most often makes, leaving structure alone.
///
/// Inside a JSON string, a raw control character is illegal and a backslash must introduce a
/// legal escape. Both have unambiguous correct spellings, so the repair is exact: a lone
/// backslash becomes a literal backslash (`\\`) and a raw newline becomes `\n`, which preserves
/// the characters the model meant to send (a shell line continuation survives as backslash +
/// newline). Outside a string every byte is copied verbatim.
fn escape_invalid_strings(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    let mut chars = input.chars().peekable();
    let mut in_string = false;

    while let Some(c) = chars.next() {
        if !in_string {
            out.push(c);
            if c == '"' {
                in_string = true;
            }
            continue;
        }

        match c {
            '"' => {
                out.push('"');
                in_string = false;
            }
            '\\' => match chars.peek().copied() {
                // A legal escape: keep the pair exactly as the model wrote it.
                Some('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') => {
                    out.push('\\');
                    out.push(chars.next().expect("peeked"));
                }
                // `\uXXXX`: kept when four hex digits really follow, escaped otherwise.
                Some('u') => {
                    let hex: String = chars.clone().skip(1).take(4).collect();
                    if hex.len() == 4 && hex.chars().all(|h| h.is_ascii_hexdigit()) {
                        out.push_str("\\u");
                        chars.next(); // consume the 'u'
                        for _ in 0..4 {
                            out.push(chars.next().expect("hex digit"));
                        }
                    } else {
                        out.push_str("\\\\");
                    }
                }
                // A lone backslash (before a raw newline, a non-escape, or the end of the
                // payload): it is a literal backslash, so escape it and let the next character
                // be handled normally.
                _ => out.push_str("\\\\"),
            },
            c if (c as u32) < 0x20 => match c {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                other => out.push_str(&format!("\\u{:04x}", other as u32)),
            },
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::FunctionCall;

    fn call(arguments: &str) -> ToolCall {
        ToolCall { id: "c1".into(), kind: "function".into(), function: FunctionCall { name: "bash".into(), arguments: arguments.into() } }
    }

    #[test]
    fn valid_arguments_are_left_exactly_alone() {
        let raw = r#"{"command":"ls -la","timeout":5}"#;
        assert_eq!(repair_tool_call_arguments(raw).as_deref(), Some(raw));
        assert_eq!(sanitize_tool_call_arguments(raw), raw);
        // Inner escapes that are already legal must survive untouched.
        let escaped = r#"{"command":"echo \"hi\"\n"}"#;
        assert_eq!(repair_tool_call_arguments(escaped).as_deref(), Some(escaped));
    }

    #[test]
    fn a_backslash_before_a_raw_newline_is_repaired_without_losing_either() {
        // The exact defect in the server log: `… && \` then a literal newline inside the JSON
        // string ("forbidden character after backslash"). The shell line continuation must
        // survive the repair, not be silently dropped.
        let raw = "{\"command\":\"cd /a && \\\nexport B=1\"}";
        let repaired = repair_tool_call_arguments(raw).expect("repairable");
        let value: Value = serde_json::from_str(&repaired).expect("the repair is valid JSON");
        assert_eq!(value["command"], Value::String("cd /a && \\\nexport B=1".into()));
    }

    #[test]
    fn a_raw_control_character_inside_a_string_is_escaped() {
        let raw = "{\"command\":\"line1\nline2\ttabbed\"}";
        let repaired = repair_tool_call_arguments(raw).expect("repairable");
        let value: Value = serde_json::from_str(&repaired).expect("the repair is valid JSON");
        assert_eq!(value["command"], Value::String("line1\nline2\ttabbed".into()));
    }

    #[test]
    fn a_truncated_payload_is_not_completed() {
        // Server log line 2: the model stopped mid-string (`… find . -name \"*_test.go`). Closing
        // the quote ourselves would run a half-written command, so the payload is refused rather
        // than completed.
        let raw = "{\"command\":\"cd /a && find . -name \\\"*_test.go";
        assert_eq!(repair_tool_call_arguments(raw), None);
        assert_eq!(sanitize_tool_call_arguments(raw), EMPTY_ARGUMENTS);
        assert_eq!(classify_arguments(raw), ArgumentsOutcome::Emptied);
    }

    #[test]
    fn an_unrepairable_payload_becomes_the_empty_object() {
        for raw in [
            "",
            "not json",
            "{\"command\":\"unterminated}",
            "{\"command\":\"echo \"unquoted\"\"}",
            "[1,2,3]",
            "\"just a string\"",
        ] {
            assert_eq!(sanitize_tool_call_arguments(raw), EMPTY_ARGUMENTS, "raw={raw:?}");
        }
    }

    #[test]
    fn double_encoded_arguments_are_unwrapped() {
        // Some models stringify the arguments object; the inner text is unambiguous.
        let raw = "\"{\\\"command\\\":\\\"ls\\\"}\"";
        assert_eq!(repair_tool_call_arguments(raw).as_deref(), Some(r#"{"command":"ls"}"#));
    }

    #[test]
    fn normalize_classifies_every_call_so_the_model_can_be_told() {
        let mut calls = vec![call(r#"{"command":"ls"}"#), call("{\"command\":\"ls \\\nmore\"}"), call("truncated {\"x\":")];
        let outcomes = normalize_tool_calls(&mut calls);
        assert_eq!(outcomes, vec![ArgumentsOutcome::Valid, ArgumentsOutcome::Repaired, ArgumentsOutcome::Emptied]);
        assert_eq!(outcomes.iter().filter(|o| o.is_malformed()).count(), 2);
        assert_eq!(calls[0].function.arguments, r#"{"command":"ls"}"#);
        assert!(is_valid_object(&calls[1].function.arguments));
        assert_eq!(calls[2].function.arguments, EMPTY_ARGUMENTS);
    }

    #[test]
    fn classify_arguments_names_each_defect() {
        assert_eq!(classify_arguments(r#"{"a":1}"#), ArgumentsOutcome::Valid);
        assert_eq!(classify_arguments("{\"command\":\"ls \\\nmore\"}"), ArgumentsOutcome::Repaired);
        assert_eq!(classify_arguments("{\"command\":\"unterminated"), ArgumentsOutcome::Emptied);
        assert_eq!(classify_arguments(""), ArgumentsOutcome::Emptied);
    }

    #[test]
    fn the_model_facing_messages_say_what_was_wrong_and_how_to_fix_it() {
        // The point of saying anything at all: the model must be able to change its output, so
        // both messages name the call as JSON and tell it how to write argument strings.
        let refusal = unrepairable_arguments_error("bash");
        assert!(refusal.starts_with("Error running tool 'bash':"), "matches the harness's tool-error shape: {refusal}");
        assert!(refusal.contains("valid JSON"), "{refusal}");
        assert!(refusal.contains("not run"), "{refusal}");
        assert!(refusal.contains("verbatim"), "{refusal}");
        assert!(REPAIRED_ARGUMENTS_NOTICE.contains("not valid JSON"), "{REPAIRED_ARGUMENTS_NOTICE}");
        assert!(REPAIRED_ARGUMENTS_NOTICE.contains("verbatim"), "{REPAIRED_ARGUMENTS_NOTICE}");
    }

    #[test]
    fn normalize_messages_reaches_assistant_tool_calls_only() {
        let user = Message::user("{\"command\":\"not a tool call\"}");
        let mut messages = vec![user.clone(), Message::assistant_tool_calls(vec![call("{\"command\":\"ls \\\nmore\"}")])];
        assert_eq!(normalize_messages(&mut messages), 1);
        assert!(is_valid_object(&messages[1].tool_calls.as_ref().unwrap()[0].function.arguments));
        // A message with no tool calls is untouched, content included.
        assert_eq!(messages[0], user);
    }

    #[test]
    fn a_tool_call_the_transcript_never_finished_is_answered_before_sending() {
        // The restart/crash shape: the assistant node is in the log, its result never was. A strict
        // provider refuses that transcript outright, so the session could never be continued again.
        let mut messages = vec![
            Message::user("carry on"),
            Message::assistant_tool_calls(vec![
                ToolCall { id: "call-a".into(), kind: "function".into(), function: FunctionCall { name: "bash".into(), arguments: "{}".into() } },
                ToolCall { id: "call-b".into(), kind: "function".into(), function: FunctionCall { name: "bash".into(), arguments: "{}".into() } },
            ]),
            // Only one of the two was answered before the process went away.
            Message::tool_result("call-a", "done"),
            Message::user("and now?"),
        ];
        assert_eq!(pair_tool_calls(&mut messages), 1);
        assert_eq!(messages.len(), 5);
        // The missing result sits with the answers, and names the call it answers.
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call-a"));
        assert_eq!(messages[3].role, "tool");
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("call-b"));
        assert_eq!(messages[3].content.as_deref(), Some(UNFINISHED_TOOL_RESULT));
        // Nothing else moved.
        assert_eq!(messages[0], Message::user("carry on"));
        assert_eq!(messages[4], Message::user("and now?"));
    }

    #[test]
    fn a_well_formed_transcript_is_left_alone() {
        let mut messages = vec![
            Message::user("go"),
            Message::assistant_tool_calls(vec![call("{}")]),
            Message::tool_result("c1", "done"),
            Message::assistant(Some("finished".into())),
        ];
        let before = messages.clone();
        assert_eq!(pair_tool_calls(&mut messages), 0);
        assert_eq!(messages, before, "a paired transcript is not rewritten");
        // A conversation with no tool calls at all is untouched too.
        let mut plain = vec![Message::user("hi"), Message::assistant(Some("hello".into()))];
        assert_eq!(pair_tool_calls(&mut plain), 0);
        assert_eq!(plain.len(), 2);
    }

    #[test]
    fn every_unanswered_call_in_a_long_log_is_paired() {
        // A log can hold more than one broken turn (the session that reported this had 34 turns
        // after the restart): each assistant's calls are answered on its own.
        let mut messages = vec![
            Message::assistant_tool_calls(vec![call("{}")]),
            Message::user("next"),
            Message::assistant_tool_calls(vec![
                ToolCall { id: "x".into(), kind: "function".into(), function: FunctionCall { name: "read".into(), arguments: "{}".into() } },
                ToolCall { id: "y".into(), kind: "function".into(), function: FunctionCall { name: "read".into(), arguments: "{}".into() } },
            ]),
        ];
        assert_eq!(pair_tool_calls(&mut messages), 3);
        // [assistant c1] [tool c1] [user] [assistant x,y] [tool x] [tool y]
        assert_eq!(messages[1].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(messages[4].tool_call_id.as_deref(), Some("x"));
        assert_eq!(messages[5].tool_call_id.as_deref(), Some("y"));
    }
}
