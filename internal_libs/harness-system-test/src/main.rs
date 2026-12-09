//! # harness-system-test
//!
//! End-to-end tests for the harness: a real [`OpenAiClient`]
//! ([`harness_client`]) driving a scripted fake agent ([`fake_server`]) over
//! loopback HTTP, exercising the concrete [`read_file`](harness_filesystem_tools)
//! tool from [`harness_filesystem_tools`].
//!
//! This is the "rust application that links to the library and does real tests":
//! it is not a unit test of one crate, but a full client↔server round trip that
//! proves the tool-calling loop, tool registration, tool errors, and the fake
//! server all work together.
//!
//! Run it with `make harness-system-test` (or `cargo run -p harness-system-test`).
//! It prints one line per scenario and exits non-zero if any scenario fails, so a
//! shell `Makefile` or CI can treat failure as failure.

mod fake_server;

use std::path::{Path, PathBuf};

use harness_client::api::{FunctionCall, ToolCall};
use harness_client::config::ClientConfig;
use harness_client::tools::CallerContext;
use harness_client::OpenAiClient;
use harness_filesystem_tools::{glob_tool, grep_tool, read_file_tool, FileSystemState};
use fake_server::{FakeServer, Script};

/// Project-local scratch base (see `AGENTS.md` — never use `/tmp`, which is
/// wiped between commands).
fn scratch_base() -> PathBuf {
    Path::new("temp").join("harness-system-test")
}

/// Create a fresh, unique scenario directory under the scratch base.
fn scenario_dir(name: &str) -> PathBuf {
    let dir = scratch_base().join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scenario dir");
    dir
}

/// Write every `(relative_path, contents)` pair into `dir`.
fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (rel, contents) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(path, contents).expect("write scenario file");
    }
}

/// Run one HTTP scenario: write the script, start the fake agent from the same
/// script file, configure `OpenAiClient` to reach it, register `read_file`, and
/// drive the tool-calling loop from `user_message`.
///
/// Returns `Ok(final_text)` when the agent finished with plain content, or `Err`
/// (the client error text) when the loop errored — e.g. an unknown tool was
/// requested. Both sides read the *same* script file: the server loads it to know
/// what to answer, and this function parses it again to log how many steps it
/// holds, so the test and the agent observe identical instructions.
/// The default path policy for a directly-registered tool. The system test drives the
/// tools in-process (no bash subprocess), so it uses the permissive default: read
/// everywhere, write the scenario workspace.
fn test_policy() -> harness_sandbox::SharedPathPolicy {
    harness_sandbox::shared_policy(harness_sandbox::PathPolicy::new())
}

async fn run_http_scenario(name: &str, user_message: &str, script_json: &str, files: &[(&str, &str)]) -> Result<String, String> {
    let dir = scenario_dir(name);
    let script_path = dir.join("script.json");
    std::fs::write(&script_path, script_json).map_err(|e| e.to_string())?;
    write_files(&dir, files);

    // Start the fake agent, loading its script from disk.
    let (_handle, addr) = FakeServer::spawn(&script_path, "127.0.0.1").await?;

    // The test reads the same script file the server loaded.
    let text = std::fs::read_to_string(&script_path).map_err(|e| e.to_string())?;
    let script: Script = serde_json::from_str(&text).map_err(|e| e.to_string())?;

    // The harness doesn't configure a provider any more: the test names its endpoint directly,
    // exactly as an operator's provider record would.
    let config = ClientConfig::new(format!("http://127.0.0.1:{}/v1", addr.port()));
    let client = OpenAiClient::from_config(&config);
    client.register(read_file_tool(FileSystemState::new(), test_policy(), std::sync::Arc::new(|_| true))).map_err(|e| e.to_string())?;

    eprintln!("  agent at {} ({} scripted step(s))", client.base_url(), script.steps.len());
    let final_content = client
        .run_agent_with_caller(user_message, CallerContext::human().with_workspace_root(Some(dir.clone())), "harness-test")
        .await
        .map_err(|e| e.to_string())?;
    eprintln!("  final assistant text: {final_content:?}");

    let _ = std::fs::remove_dir_all(&dir);
    Ok(final_content)
}

/// Run a direct tool call through the client (no HTTP) and return the result.
async fn run_direct_scenario(files: &[(&str, &str)], call: ToolCall) -> Result<Vec<(String, String)>, String> {
    let dir = scenario_dir("read_file_direct_execution");
    write_files(&dir, files);

    let config = ClientConfig::default();
    let client = OpenAiClient::from_config(&config);
    client.register(read_file_tool(FileSystemState::new(), test_policy(), std::sync::Arc::new(|_| true))).map_err(|e| e.to_string())?;

    let results = client.execute_tool_calls(&[call], &CallerContext::human().with_workspace_root(Some(dir.clone()))).await.map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(results)
}

/// Run one direct discovery-tool call (glob / grep) through the client, registering
/// the discovery tools over the scenario directory as the search root. Returns the
/// flattened tool content for matching.
async fn run_discovery_scenario(files: &[(&str, &str)], call: ToolCall) -> Result<String, String> {
    let dir = scenario_dir("discovery");
    write_files(&dir, files);

    let config = ClientConfig::default();
    let client = OpenAiClient::from_config(&config);
    client.register(glob_tool(test_policy(), std::sync::Arc::new(|_| true))).map_err(|e| e.to_string())?;
    client.register(grep_tool(test_policy(), std::sync::Arc::new(|_| true))).map_err(|e| e.to_string())?;

    let results = client.execute_tool_calls(&[call], &CallerContext::human().with_workspace_root(Some(dir.clone()))).await.map_err(|e| e.to_string())?;
    let content = results.into_iter().map(|(_, c)| c).collect::<Vec<_>>().join("\n");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(content)
}

/// Serialize a value to a compact JSON string (our controlled JSON never fails).
fn to_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value).expect("serialize script")
}

/// Build a tool-call *arguments* value as a JSON string, as the OpenAI API
/// requires `arguments` to be a stringified object.
fn read_arguments(file: &str) -> serde_json::Value {
    serde_json::json!(format!("{{\"file_path\":{}}}", to_json(&serde_json::json!({ "file_path": file }))))
}

fn tool_call_loop() -> String {
    let args = read_arguments("hello.txt");
    to_json(&serde_json::json!({
        "endpoint": "/v1/chat/completions",
        "steps": [
            {
                "match": { "message_count": 1, "has_tools": true },
                "respond_with": {
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "tool_calls",
                            "message": { "role": "assistant",
                                "tool_calls": [
                                    { "id": "call_1", "type": "function",
                                        "function": { "name": "read", "arguments": args }
                                    }
                                ]
                            }
                        }
                    ]
                }
            },
            {
                // messages = [user, assistant(tool_calls), tool_result]
                "match": { "message_count": 3, "last_role": "tool" },
                "respond_with": {
                    "id": "chatcmpl-2", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "Read hello.txt successfully." }
                        }
                    ]
                }
            }
        ]
    }))
}

fn tool_error_loop() -> String {
    let args = read_arguments("does-not-exist.txt");
    to_json(&serde_json::json!({
        "endpoint": "/v1/chat/completions",
        "steps": [
            {
                "match": { "message_count": 1, "has_tools": true },
                "respond_with": {
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "tool_calls",
                            "message": { "role": "assistant",
                                "tool_calls": [
                                    { "id": "call_1", "type": "function",
                                        "function": { "name": "read", "arguments": args }
                                    }
                                ]
                            }
                        }
                    ]
                }
            },
            {
                "match": { "message_count": 3, "last_role": "tool" },
                "respond_with": {
                    "id": "chatcmpl-2", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "The read failed, but the loop still completed." }
                        }
                    ]
                }
            }
        ]
    }))
}

fn no_tool_response() -> String {
    to_json(&serde_json::json!({
        "endpoint": "/v1/chat/completions",
        "steps": [
            {
                "match": { "message_count": 1, "has_tools": true },
                "respond_with": {
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "No tools were needed." }
                        }
                    ]
                }
            }
        ]
    }))
}

fn unknown_tool_loop() -> String {
    let args = read_arguments("x");
    to_json(&serde_json::json!({
        "endpoint": "/v1/chat/completions",
        "steps": [
            {
                "match": { "message_count": 1, "has_tools": true },
                "respond_with": {
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "tool_calls",
                            "message": { "role": "assistant",
                                "tool_calls": [
                                    { "id": "call_1", "type": "function",
                                        "function": { "name": "delete_file", "arguments": args }
                                    }
                                ]
                            }
                        }
                    ]
                }
            }
        ]
    }))
}

/// A loop whose first response carries a tool call with malformed JSON arguments — a raw newline
/// inside the string, the shape an OpenAI-compatible server rejects when the transcript is sent
/// back (llama.cpp answers 500 "Failed to parse tool call arguments as JSON").
///
/// The second step only matches when the arguments in the request **parse as an object** *and* the
/// tool result the model reads back **tells it** its arguments were malformed. Both halves matter:
/// re-sending valid JSON keeps the session alive, and the notice stops the model from writing the
/// same broken call again.
fn malformed_arguments_loop() -> String {
    let malformed = "{\"file_path\":\"hello\nworld.txt\"}";
    to_json(&serde_json::json!({
        "endpoint": "/v1/chat/completions",
        "steps": [
            {
                "match": { "message_count": 1, "has_tools": true },
                "respond_with": {
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "tool_calls",
                            "message": { "role": "assistant",
                                "tool_calls": [
                                    { "id": "call_1", "type": "function",
                                        "function": { "name": "read", "arguments": malformed }
                                    }
                                ]
                            }
                        }
                    ]
                }
            },
            {
                // messages = [user, assistant(tool_calls), tool_result]
                "match": {
                    "message_count": 3, "last_role": "tool",
                    "tool_arguments_valid": true,
                    "tool_result_contains": "were not valid JSON"
                },
                "respond_with": {
                    "id": "chatcmpl-2", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "Arguments repaired and I was told." }
                        }
                    ]
                }
            }
        ]
    }))
}

/// A loop whose tool call is malformed **beyond** repair (the model stopped mid-string). The call
/// must not run, and the model must be told why with a re-issue instruction — the second step only
/// matches on that refusal text, so the scenario fails if the harness runs the half-written call or
/// says nothing.
fn unrepairable_arguments_loop() -> String {
    let truncated = "{\"file_path\":\"hello.txt";
    to_json(&serde_json::json!({
        "endpoint": "/v1/chat/completions",
        "steps": [
            {
                "match": { "message_count": 1, "has_tools": true },
                "respond_with": {
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "tool_calls",
                            "message": { "role": "assistant",
                                "tool_calls": [
                                    { "id": "call_1", "type": "function",
                                        "function": { "name": "read", "arguments": truncated }
                                    }
                                ]
                            }
                        }
                    ]
                }
            },
            {
                "match": {
                    "message_count": 3, "last_role": "tool",
                    "tool_arguments_valid": true,
                    "tool_result_contains": "could not be repaired, so the call was not run"
                },
                "respond_with": {
                    "id": "chatcmpl-2", "object": "chat.completion", "created": 0, "model": "fake",
                    "choices": [
                        { "index": 0, "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "The call was refused and I was told why." }
                        }
                    ]
                }
            }
        ]
    }))
}

fn read_call(id: &str, path: &str) -> ToolCall {
    ToolCall { id: id.into(), kind: "function".into(), function: FunctionCall { name: "read".into(), arguments: serde_json::to_string(&serde_json::json!({ "file_path": path })).unwrap() } }
}

fn glob_call(id: &str, pattern: &str) -> ToolCall {
    ToolCall { id: id.into(), kind: "function".into(), function: FunctionCall { name: "glob".into(), arguments: serde_json::to_string(&serde_json::json!({ "pattern": pattern })).unwrap() } }
}

fn grep_call(id: &str, pattern: &str) -> ToolCall {
    ToolCall { id: id.into(), kind: "function".into(), function: FunctionCall { name: "grep".into(), arguments: serde_json::to_string(&serde_json::json!({ "pattern": pattern })).unwrap() } }
}

/// The expected outcome for a scenario that should finish successfully.
fn expect_content(name: &str, want: &str, got: Result<String, String>) -> u32 {
    match got {
        Ok(content) if content == want => {
            println!("PASS: {name}");
            0
        }
        Ok(content) => {
            println!("FAIL: {name}: unexpected content {content:?}, expected {want:?}");
            1
        }
        Err(err) => {
            println!("FAIL: {name}: expected success but got error: {err}");
            1
        }
    }
}

/// The expected outcome for a scenario that should end in an error.
fn expect_error(name: &str, got: Result<String, String>) -> u32 {
    match got {
        Ok(content) => {
            println!("FAIL: {name}: expected an error but finished with content {content:?}");
            1
        }
        Err(_) => {
            println!("PASS: {name}");
            0
        }
    }
}

/// The expected outcome for a direct tool call: check the returned content.
fn expect_read(name: &str, got: Result<Vec<(String, String)>, String>) -> u32 {
    match got {
        Ok(results) => {
            if results.len() != 1 {
                println!("FAIL: {name}: expected 1 result, got {}", results.len());
                return 1;
            }
            let content = &results[0].1;
            if content.contains("Read 'notes.txt':") && content.contains("1│line one") && content.contains("2│line two") {
                println!("PASS: {name}");
                0
            } else {
                println!("FAIL: {name}: unexpected file content {content:?}");
                1
            }
        }
        Err(err) => {
            println!("FAIL: {name}: expected a read but got error: {err}");
            1
        }
    }
}

/// The expected outcome for a discovery tool (glob / grep): unwrap the result and
/// check that the returned content contains the expected fragment.
fn expect_discovery(name: &str, want: &str, got: Result<String, String>) -> u32 {
    let content = match got {
        Ok(content) => content,
        Err(err) => {
            println!("FAIL: {name}: expected success but got error: {err}");
            return 1;
        }
    };
    if content.contains(want) {
        println!("PASS: {name}");
        0
    } else {
        println!("FAIL: {name}: expected to contain {want:?}, got {content:?}");
        1
    }
}

#[tokio::main]
async fn main() {
    let mut failures = 0u32;

    // 1. Full tool-calling loop over HTTP: the agent asks read_file, the tool
    //    reads a real file, the result is sent back, and the agent replies.
    failures += expect_content("tool_call_loop_reads_file", "Read hello.txt successfully.", {
        run_http_scenario("tool_call_loop_reads_file", "Read hello.txt for me.", &tool_call_loop(), &[("hello.txt", "hello world\n")]).await
    });

    // 2. A tool error must surface as tool content and the loop must still finish.
    failures += expect_content("tool_error_flows_through_loop", "The read failed, but the loop still completed.", {
        run_http_scenario("tool_error_flows_through_loop", "Read the missing file.", &tool_error_loop(), &[]).await
    });

    // 3. When the agent returns plain content with no tool calls, the loop ends.
    failures += expect_content("response_without_tool_calls", "No tools were needed.", {
        run_http_scenario("response_without_tool_calls", "Say hi.", &no_tool_response(), &[]).await
    });

    // 4. The agent can request a tool the harness never registered; the client
    //    must fail with a clear error rather than hang.
    failures += expect_error("unknown_tool_requested", {
        run_http_scenario("unknown_tool_requested", "Delete x.", &unknown_tool_loop(), &[]).await
    });

    // 5. Direct tool execution (no HTTP): read_file returns line-numbered
    //    contents for a real file, through the client's execution engine.
    failures += expect_read("read_file_direct_execution", {
        run_direct_scenario(&[("notes.txt", "line one\nline two\n")], read_call("call_direct", "notes.txt")).await
    });

    // 6. Direct glob: a real file is discovered through the client's execution
    //    engine (the discovery tools are the siblings of read/edit/write).
    failures += expect_discovery("glob_direct_execution", "data.txt", {
        run_discovery_scenario(&[("data.txt", "hello\n")], glob_call("call_glob", "*.txt")).await
    });

    // 7. Direct grep: a real match is found and grouped by file, through the engine.
    failures += expect_discovery("grep_direct_execution", "notes.txt:\n    2: service started", {
        run_discovery_scenario(&[("notes.txt", "noise\nservice started\nmore\nservice stopped\n")], grep_call("call_grep", "service started")).await
    });

    // 8. A model that emits malformed tool-call arguments must not poison the conversation. The
    //    agent server validates the arguments string of every assistant tool call when the
    //    transcript is sent back, so the harness has to repair it before re-sending — otherwise
    //    every later turn of the session fails. The second scripted step only matches when the
    //    arguments that come back parse as a JSON object *and* the tool result tells the model its
    //    arguments were malformed, so repairing silently does not pass.
    failures += expect_content("malformed_tool_arguments_are_repaired", "Arguments repaired and I was told.", {
        run_http_scenario("malformed_tool_arguments_are_repaired", "Read hello world.", &malformed_arguments_loop(), &[]).await
    });

    // 9. A payload malformed beyond repair must not run either: the call is refused and the model
    //    is told why, with a re-issue instruction. The second step only matches on that refusal.
    failures += expect_content("unrepairable_tool_arguments_are_refused", "The call was refused and I was told why.", {
        run_http_scenario("unrepairable_tool_arguments_are_refused", "Read hello.", &unrepairable_arguments_loop(), &[]).await
    });

    println!();
    if failures == 0 {
        println!("PASS: all harness-system-test scenarios succeeded");
        std::process::exit(0);
    } else {
        println!("FAIL: {failures} scenario(s) failed");
        std::process::exit(1);
    }
}
