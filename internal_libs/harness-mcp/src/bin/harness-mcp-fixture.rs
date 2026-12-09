//! A tiny, dependency-free MCP server that speaks the **Tools** capability over stdio.
//!
//! It exists for two reasons, and both matter:
//!
//! * the bridge's tests drive it as a real child process — real pipes, real JSON-RPC, real
//!   process death — instead of mocking the transport;
//! * an operator can point a declared server at it (`command: harness-mcp-fixture`) to watch a
//!   bridged tool round-trip end to end, which is what `docs/running.md` documents.
//!
//! It is deliberately *not* a general MCP implementation: it implements exactly the methods the
//! bridge speaks, plus the awkward corners the bridge has to handle (pagination, a duplicate
//! listing, a missing Tools capability, an `isError` result, a client-directed request, a live
//! `tools/list_changed`, a hanging call, and a crash).

use std::io::{BufRead, Write};

use serde_json::{json, Value};

/// The 1x1 PNG the `image` tool returns.
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    let mode = mode.strip_prefix("--mode=").unwrap_or("normal").to_string();
    // A server that dies before saying anything: the bridge's reconnect budget is what has to
    // run out, and its tools must never be published.
    if mode == "exit" {
        std::process::exit(7);
    }
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut announced = false;
    let mut asked_client = false;

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
        let id = message.get("id").cloned();
        match method {
            "initialize" => {
                let capabilities = if mode == "no-tools" { json!({}) } else { json!({ "tools": { "listChanged": true } }) };
                reply(
                    &mut stdout,
                    id,
                    json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": capabilities,
                        "serverInfo": { "name": "harness-mcp-fixture", "version": "1.0.0" },
                    }),
                );
            }
            "notifications/initialized" => {}
            "tools/list" => {
                let cursor = message.get("params").and_then(|params| params.get("cursor")).and_then(Value::as_str);
                let listed = match (mode.as_str(), cursor) {
                    // A malformed listing: the same name twice.
                    ("duplicate", _) => json!({
                        "tools": [
                            { "name": "echo", "description": "first", "inputSchema": { "type": "object" } },
                            { "name": "echo", "description": "again", "inputSchema": { "type": "object" } }
                        ]
                    }),
                    // A listing with one unusable schema beside a good tool: the bridge skips
                    // the broken one and keeps the rest (spec §8).
                    ("bad-schema", _) => json!({
                        "tools": [
                            tool("broken", "A tool whose schema is not an object.", json!("not-an-object")),
                            tool("echo", "Echo the text back.", json!({
                                "type": "object",
                                "properties": { "text": { "type": "string" } },
                                "required": ["text"]
                            }))
                        ]
                    }),
                    // Two pages: the caller has to follow `nextCursor` to see everything.
                    (_, None) => json!({
                        "tools": [
                            tool("echo", "Echo the text back.", json!({
                                "type": "object",
                                "properties": { "text": { "type": "string" } },
                                "required": ["text"]
                            })),
                            tool("add", "Add two integers.", json!({
                                "type": "object",
                                "properties": { "a": { "type": "integer" }, "b": { "type": "integer" } },
                                "required": ["a", "b"]
                            }))
                        ],
                        "nextCursor": "page-2"
                    }),
                    (_, Some(_)) => {
                        let mut tools = vec![
                            tool("fail", "Always fails.", json!({ "type": "object" })),
                            tool("image", "Return a 1x1 PNG.", json!({ "type": "object" })),
                            tool("mixed", "Return text, a resource and an unknown block.", json!({ "type": "object" })),
                            tool("ask_client", "Ask the connected client for something it does not provide.", json!({ "type": "object" })),
                            tool("notify_change", "Publish a tool-list change.", json!({ "type": "object" })),
                            tool("crash", "Terminate the server process.", json!({ "type": "object" })),
                            tool("hang", "Never answer.", json!({ "type": "object" })),
                            tool("env", "Return the environment this process was given.", json!({ "type": "object" })),
                            tool(
                                "a-very-long-tool-name-that-will-not-fit-in-sixty-four-characters-with-the-prefix",
                                "A name long enough to force the deterministic shortening.",
                                json!({ "type": "object" }),
                            ),
                        ];
                        // After a `tools/list_changed`, the listing grows: the bridge has to
                        // notice the new tool without a restart.
                        if announced {
                            tools.push(tool("late", "Appeared after a list change.", json!({ "type": "object" })));
                        }
                        json!({ "tools": tools })
                    }
                };
                reply(&mut stdout, id, listed);
            }
            "tools/call" => {
                let name = message
                    .get("params")
                    .and_then(|params| params.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let arguments = message
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match name.as_str() {
                    "echo" => {
                        let text = arguments.get("text").and_then(Value::as_str).unwrap_or_default();
                        reply(&mut stdout, id, json!({ "content": [{ "type": "text", "text": text }] }));
                    }
                    "add" => {
                        let a = arguments.get("a").and_then(Value::as_i64).unwrap_or(0);
                        let b = arguments.get("b").and_then(Value::as_i64).unwrap_or(0);
                        reply(&mut stdout, id, json!({ "content": [{ "type": "text", "text": (a + b).to_string() }] }));
                    }
                    "fail" => {
                        reply(
                            &mut stdout,
                            id,
                            json!({ "content": [{ "type": "text", "text": "the fixture refused" }], "isError": true }),
                        );
                    }
                    "image" => {
                        reply(
                            &mut stdout,
                            id,
                            json!({ "content": [{ "type": "image", "data": PNG_1X1, "mimeType": "image/png" }] }),
                        );
                    }
                    "mixed" => {
                        reply(
                            &mut stdout,
                            id,
                            json!({ "content": [
                                { "type": "text", "text": "before" },
                                { "type": "text", "text": "and after" },
                                { "type": "resource", "resource": { "uri": "file:///tmp/notes.md", "name": "notes" } },
                                { "type": "audio", "data": "AAAA" }
                            ] }),
                        );
                    }
                    "ask_client" => {
                        // A server→client request: the bridge is tools-only, so it must refuse
                        // rather than leave the server waiting.
                        if !asked_client {
                            asked_client = true;
                            writeln!(stdout, "{}", json!({ "jsonrpc": "2.0", "id": 9001, "method": "roots/list" })).ok();
                            stdout.flush().ok();
                        }
                        reply(&mut stdout, id, json!({ "content": [{ "type": "text", "text": "asked" }] }));
                    }
                    "notify_change" => {
                        announced = true;
                        writeln!(stdout, "{}", json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })).ok();
                        stdout.flush().ok();
                        reply(&mut stdout, id, json!({ "content": [{ "type": "text", "text": "announced" }] }));
                    }
                    "crash" => {
                        // Die without answering: the bridge has to fail the call and recover.
                        std::process::exit(3);
                    }
                    "env" => {
                        let vars: std::collections::BTreeMap<String, String> = std::env::vars().collect();
                        let text = serde_json::to_string(&vars).unwrap_or_else(|_| "{}".to_string());
                        reply(&mut stdout, id, json!({ "content": [{ "type": "text", "text": text }] }));
                    }
                    "hang" => {
                        // Stay alive and silent: the bridge's own deadline is what has to end
                        // this call.
                        std::thread::sleep(std::time::Duration::from_secs(60));
                    }
                    other => {
                        if let Some(id) = id {
                            writeln!(
                                stdout,
                                "{}",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32602, "message": format!("unknown tool '{other}'") }
                                })
                            )
                            .ok();
                            stdout.flush().ok();
                        }
                    }
                }
            }
            _ => {
                if let Some(id) = id {
                    writeln!(
                        stdout,
                        "{}",
                        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } })
                    )
                    .ok();
                    stdout.flush().ok();
                }
            }
        }
    }
}

/// One remote tool definition.
fn tool(name: &str, description: &str, schema: Value) -> Value {
    json!({ "name": name, "description": description, "inputSchema": schema })
}

/// Answer a request.
fn reply(stdout: &mut std::io::Stdout, id: Option<Value>, result: Value) {
    let Some(id) = id else { return };
    writeln!(stdout, "{}", json!({ "jsonrpc": "2.0", "id": id, "result": result })).ok();
    stdout.flush().ok();
}
