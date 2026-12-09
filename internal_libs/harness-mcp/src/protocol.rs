//! The wire protocol: JSON-RPC 2.0 messages, the three MCP methods the bridge speaks, and the
//! normalization of what a server sends back.
//!
//! Only the **Tools** capability is implemented on purpose (spec: "Tools-Only Capability
//! Boundary"): `initialize`, `tools/list` and `tools/call`, plus the
//! `notifications/tools/list_changed` notification. A server that asks the *client* for
//! something (`sampling/createMessage`, `roots/list`, …) gets a JSON-RPC error back, so it
//! never waits forever on a capability this bridge does not advertise.

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::ServerSpec;

/// The protocol revision the bridge announces.
pub const PROTOCOL_VERSION: &str = "2024-11-05";
/// The client name reported during the handshake.
pub const CLIENT_NAME: &str = "handyman-harness";

/// One outgoing JSON-RPC request. `params` is omitted when a method takes none.
#[derive(Debug, Serialize)]
pub struct RpcRequest<'a> {
    /// Always `"2.0"`.
    pub jsonrpc: &'static str,
    /// The correlation id.
    pub id: u64,
    /// The method name.
    pub method: &'a str,
    /// Its parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl<'a> RpcRequest<'a> {
    /// Build a request.
    pub fn new(id: u64, method: &'a str, params: Option<Value>) -> Self {
        RpcRequest { jsonrpc: "2.0", id, method, params }
    }
}

/// One outgoing JSON-RPC notification (no id, no answer).
#[derive(Debug, Serialize)]
pub struct RpcNotification<'a> {
    /// Always `"2.0"`.
    pub jsonrpc: &'static str,
    /// The method name.
    pub method: &'a str,
    /// Its parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl<'a> RpcNotification<'a> {
    /// Build a notification.
    pub fn new(method: &'a str, params: Option<Value>) -> Self {
        RpcNotification { jsonrpc: "2.0", method, params }
    }
}

/// Why a JSON-RPC call failed.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct RpcError {
    /// The numeric code.
    #[serde(default)]
    pub code: i64,
    /// The server's message.
    #[serde(default)]
    pub message: String,
    /// Optional structured detail.
    #[serde(default)]
    pub data: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.trim().is_empty() {
            write!(f, "JSON-RPC error {}", self.code)
        } else {
            write!(f, "{} (JSON-RPC error {})", self.message, self.code)
        }
    }
}

/// Any message read off a transport: a response to us, a notification, or a server request.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Incoming {
    /// Present on a response, and on a server→client request.
    #[serde(default)]
    pub id: Option<Value>,
    /// Present on a notification, and on a server→client request.
    #[serde(default)]
    pub method: Option<String>,
    /// A successful response body.
    #[serde(default)]
    pub result: Option<Value>,
    /// A failed response.
    #[serde(default)]
    pub error: Option<RpcError>,
    /// A request's parameters.
    #[serde(default)]
    pub params: Option<Value>,
}

impl Incoming {
    /// Whether this is a response to one of our requests.
    pub fn is_response(&self) -> bool {
        self.id.is_some() && self.method.is_none()
    }

    /// Whether this is a notification (no id).
    pub fn is_notification(&self) -> bool {
        self.id.is_none() && self.method.is_some()
    }

    /// Whether the server is asking *us* to do something.
    pub fn is_request(&self) -> bool {
        self.id.is_some() && self.method.is_some()
    }
}

/// The `initialize` parameters.
pub fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": { "name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION") },
    })
}

/// What the server answered to `initialize`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// The revision the server will speak.
    #[serde(default)]
    pub protocol_version: String,
    /// What the server can do.
    #[serde(default)]
    pub capabilities: ServerCapabilities,
    /// Who the server says it is.
    #[serde(default)]
    pub server_info: Option<ServerInfo>,
}

/// The server's advertised capabilities (only `tools` matters here).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ServerCapabilities {
    /// Present when the server publishes tools.
    #[serde(default)]
    pub tools: Option<Value>,
}

impl InitializeResult {
    /// Whether the server supports the Tools capability. A server that does not is refused:
    /// the bridge has nothing to bridge (resources and prompts are out of scope by design).
    pub fn supports_tools(&self) -> bool {
        self.capabilities.tools.is_some()
    }

    /// The server's name, for the logs.
    pub fn server_label(&self) -> String {
        match &self.server_info {
            Some(info) => format!("{} {}", info.name, info.version),
            None => "an unnamed server".to_string(),
        }
    }
}

/// The `serverInfo` object.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ServerInfo {
    /// The implementation name.
    #[serde(default)]
    pub name: String,
    /// Its version.
    #[serde(default)]
    pub version: String,
}

/// One tool as the server advertises it.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTool {
    /// The raw name (what `tools/call` must send back).
    pub name: String,
    /// The optional human title.
    #[serde(default)]
    pub title: Option<String>,
    /// The model-facing description.
    #[serde(default)]
    pub description: Option<String>,
    /// The JSON Schema of its arguments.
    #[serde(default)]
    pub input_schema: Option<Value>,
}

impl RemoteTool {
    /// The description the model reads (the title is a fallback for a server that sends none).
    pub fn model_description(&self) -> String {
        let text = self
            .description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .or_else(|| self.title.as_deref().map(str::trim).filter(|text| !text.is_empty()));
        text.unwrap_or("A tool published by an external MCP server.").to_string()
    }

    /// The parameter schema, defaulting to "no arguments" when the server sends none.
    pub fn parameters(&self) -> Value {
        match &self.input_schema {
            Some(schema) if schema.is_object() => schema.clone(),
            _ => json!({ "type": "object", "properties": {} }),
        }
    }
}

/// The `tools/list` result (paged: `nextCursor` continues the listing).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolsListResult {
    /// The page's tools.
    #[serde(default)]
    pub tools: Vec<RemoteTool>,
    /// The cursor for the next page, when there is one.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// The `tools/call` result.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    /// The returned content blocks (kept as raw JSON: an unknown type must not fail the call).
    #[serde(default)]
    pub content: Vec<Value>,
    /// Whether the server considers this call a failure.
    #[serde(default)]
    pub is_error: bool,
}

/// Why a tool result could not be turned into model-facing text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRejected {
    /// The sentence shown in place of the image.
    pub message: String,
}

/// How to normalize a result's content blocks.
pub struct NormalizeOptions<'a> {
    /// Whether the caller's model route accepts images.
    pub images_supported: bool,
    /// Persists one decoded image and returns the path to reference it by. The error string is
    /// reported inline (a failed attachment must not fail the whole tool call).
    pub save_image: &'a mut dyn FnMut(&[u8], &str) -> Result<String, String>,
}

/// Turn MCP content blocks into the text the model reads (spec §6.2).
///
/// Consecutive text blocks are merged with newlines; every other block becomes its own line.
/// Nothing is dropped silently: an unsupported block names its type, and an image the route
/// cannot accept says so instead of disappearing.
pub fn normalize_content(content: &[Value], options: &mut NormalizeOptions<'_>) -> String {
    let mut pieces: Vec<String> = Vec::new();
    let mut last_was_text = false;
    for block in content {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("unknown");
        if kind == "text" {
            let text = block.get("text").and_then(Value::as_str).unwrap_or_default();
            if last_was_text {
                if let Some(previous) = pieces.last_mut() {
                    if !previous.is_empty() && !text.is_empty() {
                        previous.push('\n');
                    }
                    previous.push_str(text);
                }
            } else {
                pieces.push(text.to_string());
                last_was_text = true;
            }
            continue;
        }
        last_was_text = false;
        match kind {
            "image" => pieces.push(normalize_image(block, options)),
            "resource" => {
                let resource = block.get("resource").cloned().unwrap_or(Value::Null);
                let name = resource
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| resource.get("uri").and_then(Value::as_str))
                    .unwrap_or("unnamed");
                let uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
                pieces.push(format!("[Resource: {name} ({uri})]"));
            }
            other => pieces.push(format!("[Unsupported MCP content block: {other}]")),
        }
    }
    pieces.join("\n")
}

/// One image block, normalized (spec §6.2).
fn normalize_image(block: &Value, options: &mut NormalizeOptions<'_>) -> String {
    let data = block.get("data").and_then(Value::as_str).unwrap_or_default();
    let declared = block.get("mimeType").and_then(Value::as_str).unwrap_or_default();
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
        return "[Unsupported MCP content block: image (not valid base64)]".to_string();
    };
    let Some(format) = detect_raster_format(&bytes, declared) else {
        return format!("[Unsupported MCP content block: image ({declared})]");
    };
    if !options.images_supported {
        return "[Image content omitted: the current model route does not declare vision input capability]".to_string();
    }
    match (options.save_image)(&bytes, format) {
        Ok(path) => json!({
            "type": "image",
            "source": { "type": "file_path", "file_path": path },
            "format": format,
        })
        .to_string(),
        Err(reason) => format!("[Image content could not be stored: {reason}]"),
    }
}

/// The raster format of `bytes`, when it is one the harness can attach (spec §6.2: png, jpeg,
/// webp, gif). The declared MIME type is a hint, never the authority: the magic bytes decide.
pub fn detect_raster_format(bytes: &[u8], declared_mime: &str) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    // No magic bytes: fall back to a declared canonical type rather than refusing outright.
    match declared_mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpeg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

/// The MCP method that asks the client to do something (never advertised, always refused).
pub fn unsupported_server_request_message(method: &str) -> String {
    format!("this harness is a tools-only MCP client and does not implement '{method}'")
}

/// The server's own label for logs, from a spec.
pub fn describe_server(spec: &ServerSpec) -> String {
    match spec.transport {
        crate::config::Transport::Stdio => {
            format!("{} ({})", spec.server_name, spec.command.clone().unwrap_or_default())
        }
        crate::config::Transport::StreamableHttp => {
            format!("{} ({})", spec.server_name, spec.url.clone().unwrap_or_default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `save_image` sink that records what it was handed.
    fn recorder(calls: &mut Vec<(Vec<u8>, String)>) -> impl FnMut(&[u8], &str) -> Result<String, String> + '_ {
        move |bytes: &[u8], format: &str| {
            calls.push((bytes.to_vec(), format.to_string()));
            Ok(format!("/tmp/attachment.{format}"))
        }
    }

    #[test]
    fn consecutive_text_blocks_are_joined_with_newlines() {
        let content = vec![
            json!({ "type": "text", "text": "first" }),
            json!({ "type": "text", "text": "second" }),
        ];
        let mut saves = Vec::new();
        let mut save = recorder(&mut saves);
        let mut options = NormalizeOptions { images_supported: true, save_image: &mut save };
        assert_eq!(normalize_content(&content, &mut options), "first\nsecond");
    }

    #[test]
    fn a_resource_block_becomes_a_readable_reference() {
        let content = vec![json!({
            "type": "resource",
            "resource": { "uri": "file:///etc/hosts", "name": "hosts" }
        })];
        let mut saves = Vec::new();
        let mut save = recorder(&mut saves);
        let mut options = NormalizeOptions { images_supported: true, save_image: &mut save };
        assert_eq!(normalize_content(&content, &mut options), "[Resource: hosts (file:///etc/hosts)]");
    }

    #[test]
    fn an_unsupported_block_names_its_type_instead_of_vanishing() {
        let content = vec![
            json!({ "type": "audio", "data": "AAAA" }),
            json!({ "type": "text", "text": "after" }),
        ];
        let mut saves = Vec::new();
        let mut save = recorder(&mut saves);
        let mut options = NormalizeOptions { images_supported: true, save_image: &mut save };
        let text = normalize_content(&content, &mut options);
        assert!(text.contains("[Unsupported MCP content block: audio]"), "{text}");
        assert!(text.ends_with("after"), "{text}");
    }

    #[test]
    fn an_image_is_stored_and_referenced_when_the_route_has_vision() {
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let content = vec![json!({ "type": "image", "data": encoded, "mimeType": "image/png" })];
        let mut saves = Vec::new();
        let text = {
            let mut save = recorder(&mut saves);
            let mut options = NormalizeOptions { images_supported: true, save_image: &mut save };
            normalize_content(&content, &mut options)
        };
        assert_eq!(saves.len(), 1);
        assert_eq!(saves[0].1, "png");
        assert_eq!(saves[0].0, png);
        let parsed: Value = serde_json::from_str(&text).expect("a structured attachment");
        assert_eq!(parsed["type"], "image");
        assert_eq!(parsed["source"]["type"], "file_path");
        assert_eq!(parsed["format"], "png");
    }

    #[test]
    fn an_image_says_so_when_the_route_has_no_vision() {
        let encoded = base64::engine::general_purpose::STANDARD.encode([0xff, 0xd8, 0xff, 0x00]);
        let content = vec![json!({ "type": "image", "data": encoded, "mimeType": "image/jpeg" })];
        let mut saves = Vec::new();
        let text = {
            let mut save = recorder(&mut saves);
            let mut options = NormalizeOptions { images_supported: false, save_image: &mut save };
            normalize_content(&content, &mut options)
        };
        assert!(saves.is_empty(), "no bytes are written for a route that cannot use them");
        assert!(text.contains("does not declare vision input capability"), "{text}");
    }

    #[test]
    fn a_failing_attachment_is_reported_inline() {
        let encoded = base64::engine::general_purpose::STANDARD.encode([0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        let content = vec![json!({ "type": "image", "data": encoded, "mimeType": "image/png" })];
        let mut options = NormalizeOptions {
            images_supported: true,
            save_image: &mut |_bytes: &[u8], _format: &str| Err("disk on fire".to_string()),
        };
        let text = normalize_content(&content, &mut options);
        assert!(text.contains("could not be stored: disk on fire"), "{text}");
    }

    #[test]
    fn a_broken_image_block_is_reported_rather_than_fatal() {
        let content = vec![json!({ "type": "image", "data": "not base64!!", "mimeType": "image/png" })];
        let mut saves = Vec::new();
        let mut save = recorder(&mut saves);
        let mut options = NormalizeOptions { images_supported: true, save_image: &mut save };
        assert!(normalize_content(&content, &mut options).contains("not valid base64"));
    }

    #[test]
    fn messages_are_classified_by_shape() {
        let response: Incoming = serde_json::from_value(json!({ "jsonrpc": "2.0", "id": 7, "result": {} })).unwrap();
        assert!(response.is_response());
        let notification: Incoming = serde_json::from_value(json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })).unwrap();
        assert!(notification.is_notification());
        let request: Incoming = serde_json::from_value(json!({ "jsonrpc": "2.0", "id": 1, "method": "roots/list" })).unwrap();
        assert!(request.is_request());
    }

    #[test]
    fn a_tool_without_a_description_or_schema_still_projects() {
        let tool: RemoteTool = serde_json::from_value(json!({ "name": "bare" })).unwrap();
        assert!(tool.model_description().contains("external MCP server"));
        assert_eq!(tool.parameters(), json!({ "type": "object", "properties": {} }));
    }
}
