//! A fake OpenAI-compatible agent, driven by a JSON script.
//!
//! This is the "agent" the system test talks to over HTTP. It is not a model:
//! it is a scripted stand-in that returns a predetermined response for each
//! request, so the harness's client loop can be exercised deterministically
//! without any real network service or credentials.
//!
//! The script is a JSON file (see [`Script`]) listing ordered `steps`. For every
//! `POST /v1/chat/completions` the server walks the steps from where it left off
//! and serves the first one whose `match` predicate describes the request body.
//! Because a step only matches when the request has the expected shape, a mismatch
//! surfaces as an HTTP 500 — which turns "the agent answered the wrong step" into
//! a hard, obvious failure.
//!
//! ```json
//! {
//!   "endpoint": "/v1/chat/completions",
//!   "steps": [
//!     {
//!       "match": { "message_count": 1, "has_tools": true },
//!       "respond_with": { "id": "c1", "choices": [ { "index": 0,
//!         "finish_reason": "tool_calls",
//!         "message": { "role": "assistant",
//!           "tool_calls": [ { "id": "call_1", "type": "function",
//!             "function": { "name": "read_file",
//!               "arguments": "{\"path\":\"hello.txt\"}" } ] } } ] } }
//!     },
//!     {
//!       "match": { "message_count": 2, "last_role": "tool" },
//!       "respond_with": { "id": "c2", "choices": [ { "index": 0,
//!         "finish_reason": "stop",
//!         "message": { "role": "assistant", "content": "done" } } ] } }
//!   ]
//! }
//! ```

use std::path::Path;

use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpListener;

/// A parsed script: the endpoint plus an ordered list of scripted steps.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Script {
    /// The request path the server answers on. Defaults to the OpenAI path.
    #[serde(default = "default_endpoint")]
    pub endpoint: String,

    /// The ordered scripted steps.
    pub steps: Vec<Step>,
}

fn default_endpoint() -> String {
    "/v1/chat/completions".to_string()
}

/// One scripted request/response pair.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    /// Predicates the incoming request must satisfy for this step to apply.
    /// Every field is optional; an empty match always succeeds.
    #[serde(rename = "match", default)]
    pub predicate: Match,

    /// The exact chat-completion response to return when this step matches.
    #[serde(rename = "respond_with")]
    pub response: Value,
}

/// Predicates evaluated against a request body's JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Match {
    /// Expected number of messages in the request.
    #[serde(default)]
    pub message_count: Option<usize>,

    /// Whether the request includes a `tools` array.
    #[serde(default)]
    pub has_tools: Option<bool>,

    /// Expected role of the last message in the request.
    #[serde(default)]
    pub last_role: Option<String>,

    /// Whether any message in the request carries tool calls.
    #[serde(default)]
    pub has_tool_calls: Option<bool>,

    /// Whether every `tool_calls[].function.arguments` string in the request parses as a JSON
    /// object.
    ///
    /// An OpenAI-compatible server validates these strings when a transcript is sent back — and
    /// llama.cpp rejects the **whole request** with HTTP 500 when one is malformed — so a scenario
    /// asserts this to prove the harness repaired a bad call before re-sending it.
    #[serde(default)]
    pub tool_arguments_valid: Option<bool>,

    /// A substring that must appear in the content of some `tool`-role message.
    ///
    /// This is how a scenario proves the model was **told** about a malformed call: the harness's
    /// feedback reaches the agent as an ordinary tool result, so the step that reads it only
    /// matches when the notice (or refusal) is actually there.
    #[serde(default)]
    pub tool_result_contains: Option<String>,
}

impl Match {
    /// Evaluate every present predicate against `request`.
    pub fn matches(&self, request: &Value) -> bool {
        let messages = request.get("messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();

        if let Some(expected) = self.message_count {
            if messages.len() != expected {
                return false;
            }
        }

        if let Some(expected) = self.has_tools {
            let has = request.get("tools").map_or(false, |t| !t.is_null());
            if has != expected {
                return false;
            }
        }

        if let Some(expected) = &self.last_role {
            let last = messages.last().and_then(|m| m.get("role")).and_then(|r| r.as_str());
            if last != Some(expected.as_str()) {
                return false;
            }
        }

        if let Some(expected) = self.has_tool_calls {
            let has = messages.iter().any(|m| m.get("tool_calls").map_or(false, |t| !t.is_null()));
            if has != expected {
                return false;
            }
        }

        if let Some(expected) = self.tool_arguments_valid {
            let valid = messages.iter().all(|message| {
                message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map_or(true, |calls| calls.iter().all(|call| arguments_are_an_object(call)))
            });
            if valid != expected {
                return false;
            }
        }

        if let Some(needle) = &self.tool_result_contains {
            let found = messages.iter().any(|message| {
                message.get("role").and_then(Value::as_str) == Some("tool")
                    && message.get("content").and_then(Value::as_str).map_or(false, |content| content.contains(needle.as_str()))
            });
            if !found {
                return false;
            }
        }

        true
    }
}

/// Whether one tool call's `function.arguments` is a JSON object.
///
/// A call with no arguments field is not a claim either way and counts as valid, so the predicate
/// only ever fails on the shape a server actually rejects: an `arguments` string that does not
/// parse.
fn arguments_are_an_object(call: &Value) -> bool {
    match call.get("function").and_then(|f| f.get("arguments")) {
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).map(|v| v.is_object()).unwrap_or(false),
        _ => true,
    }
}

/// Shared per-server state: the script steps and the cursor into them.
#[derive(Clone)]
struct ServerState {
    steps: std::sync::Arc<std::sync::Mutex<Vec<Step>>>,
    cursor: std::sync::Arc<std::sync::Mutex<usize>>,
}

/// A scripted fake agent backed by an axum router.
pub struct FakeServer {
    endpoint: String,
    steps: std::sync::Arc<std::sync::Mutex<Vec<Step>>>,
}

impl FakeServer {
    /// Parse a [`Script`] from an in-memory JSON string.
    pub fn from_json(json: &str) -> Result<Self, String> {
        let script: Script = serde_json::from_str(json).map_err(|e| e.to_string())?;
        Ok(Self::from_script(script))
    }

    /// Build a fake server from an already-parsed [`Script`].
    pub fn from_script(script: Script) -> Self {
        Self { endpoint: script.endpoint, steps: std::sync::Arc::new(std::sync::Mutex::new(script.steps)) }
    }

    /// Load and parse a script from a JSON file on disk.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        Self::from_json(&text)
    }

    /// The axum router that answers chat-completion requests from the script.
    pub fn router(self) -> Router {
        let state = ServerState {
            steps: self.steps.clone(),
            cursor: std::sync::Arc::new(std::sync::Mutex::new(0)),
        };

        Router::new()
            .route(&self.endpoint, post(handle))
            .with_state(state)
    }

    /// Bind an ephemeral loopback listener and serve this script on it.
    ///
    /// Returns the address the server is listening on. The server runs until the
    /// returned [`tokio::task::JoinHandle`] is awaited or the process exits.
    pub async fn spawn(path: &Path, host: &str) -> Result<(tokio::task::JoinHandle<()>, std::net::SocketAddr), String> {
        let server = Self::load(path)?;
        let listener = TcpListener::bind(format!("{host}:0")).await.map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let handle = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, server.router()).await {
                eprintln!("fake agent server error: {e}");
            }
        });
        Ok((handle, addr))
    }
}

/// The request handler: serve the next matching scripted step.
async fn handle(State(state): State<ServerState>, body: String) -> (StatusCode, Json<Value>) {
    // Find the next un-served step whose predicate matches this request.
    let (_index, response) = {
        let steps = state.steps.lock().expect("script mutex poisoned");
        let mut cursor = state.cursor.lock().expect("cursor mutex poisoned");

        match steps.iter().position(|step| step.predicate.matches(&serde_json::from_str(&body).unwrap_or(Value::Null))) {
            Some(found) => {
                *cursor = found + 1;
                (found, steps[found].response.clone())
            }
            None => return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": "no scripted step matched the request" }))),
        }
    };

    (StatusCode::OK, Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_match_always_matches() {
        let m = Match::default();
        assert!(m.matches(&serde_json::json!({ "messages": [], "tools": null })));
        assert!(m.matches(&serde_json::json!({ "messages": [ { "role": "user" } ], "tools": [] })));
    }

    #[test]
    fn predicate_evaluates_request_shape() {
        let has_tools = Match { has_tools: Some(true), ..Default::default() };
        assert!(has_tools.matches(&serde_json::json!({ "messages": [], "tools": [] })));
        assert!(!has_tools.matches(&serde_json::json!({ "messages": [], "tools": null })));

        let last = Match { last_role: Some("tool".to_string()), ..Default::default() };
        let req = serde_json::json!({ "messages": [ { "role": "user" }, { "role": "tool", "content": "x" } ] });
        assert!(last.matches(&req));
        assert!(!last.matches(&serde_json::json!({ "messages": [ { "role": "user" } ] })));

        let count = Match { message_count: Some(2), has_tool_calls: Some(true), ..Default::default() };
        let req2 = serde_json::json!({
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "tool_calls": [ { "id": "c1" } ] }
            ]
        });
        assert!(count.matches(&req2));
        assert!(!count.matches(&serde_json::json!({ "messages": [ { "role": "user" } ] })));
    }

    #[test]
    fn tool_arguments_valid_mirrors_the_server_side_validation() {
        let predicate = Match { tool_arguments_valid: Some(true), ..Default::default() };
        let valid = serde_json::json!({ "messages": [ { "role": "assistant", "tool_calls": [
            { "id": "c1", "function": { "name": "read", "arguments": "{\"file_path\":\"a\"}" } } ] } ] });
        assert!(predicate.matches(&valid));

        // A raw newline inside the string is exactly what llama.cpp rejects with a 500.
        let malformed = serde_json::json!({ "messages": [ { "role": "assistant", "tool_calls": [
            { "id": "c1", "function": { "name": "read", "arguments": "{\"file_path\":\"a\nb\"}" } } ] } ] });
        assert!(!predicate.matches(&malformed));

        // The inverse predicate is what fails a scenario: it matches the malformed request.
        let inverted = Match { tool_arguments_valid: Some(false), ..Default::default() };
        assert!(inverted.matches(&malformed));
        assert!(!inverted.matches(&valid));
    }

    #[test]
    fn tool_result_contains_reads_the_feedback_the_model_gets() {
        let predicate = Match { tool_result_contains: Some("not valid JSON".to_string()), ..Default::default() };
        let told = serde_json::json!({ "messages": [
            { "role": "assistant", "tool_calls": [ { "id": "c1" } ] },
            { "role": "tool", "tool_call_id": "c1", "content": "[harness] This call's arguments were not valid JSON; …" } ] });
        assert!(predicate.matches(&told));

        // Feedback must be in a *tool* result: the same words in an assistant message are not it.
        let elsewhere = serde_json::json!({ "messages": [ { "role": "assistant", "content": "not valid JSON" } ] });
        assert!(!predicate.matches(&elsewhere));
    }
}
