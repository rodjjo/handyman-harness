//! Minimal subset of the OpenAI *chat completions* wire types used by the
//! harness.
//!
//! These types model only the pieces this harness needs: a stream of
//! [`Message`]s, optional [`ToolDefinition`]s sent to the model, and the
//! [`ChatCompletionResponse`] it returns — including tool calls and the final
//! assistant content.
//!
//! The shapes follow the OpenAI API closely so the client is compatible with
//! any OpenAI-compatible endpoint, but `serde` is configured defensively
//! (`default`, `skip_serializing_if`, optional fields) so it tolerates
//! slightly different vendors too.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default value for the OpenAI `type: "function"` field on tool definitions.
fn function_type() -> String {
    "function".to_string()
}

/// Default value for the OpenAI `type: "function"` field on tool calls.
fn tool_call_type() -> String {
    "function".to_string()
}

/// A single chat message in the conversation.
///
/// The same struct is used for both directions:
///
/// - sent to the model as a `user`, `system`, or `assistant` message, or as a
///   `tool` result;
/// - read back from the model as an `assistant` message that may carry
///   [`ToolCall`]s.
///
/// A message may also carry [`ImagePart`]s (vision input). `Serialize` is written by hand for
/// that reason: text-only messages go out exactly as they always did (`content` is a **string**),
/// and a message with images goes out in the OpenAI **multimodal** shape (`content` is an array
/// of `text` / `image_url` parts). Keeping the text-only shape byte-identical matters — it is what
/// every non-vision endpoint, and the provider's prefix cache, already see.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Message {
    /// The role of the message author: `system`, `user`, `assistant`, or `tool`.
    pub role: String,

    /// The text content. `None` for an assistant message that only carries tool
    /// calls, and for tool messages it holds the tool's textual result.
    pub content: Option<String>,

    /// Tool calls requested by the model. Present when the assistant responds
    /// with `finish_reason: "tool_calls"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,

    /// Which tool call this message is the result of (tool-role messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,

    /// Optional name, used by some endpoints for tool-message bookkeeping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Images attached to this message, in the order they were attached.
    ///
    /// Empty for every message that is not a vision input, which is the common case. Not
    /// serialized as a field of its own: the parts *are* the message's `content` (see the type
    /// comment), so this is read only by the request builder and the tests.
    #[serde(default, skip)]
    pub images: Vec<ImagePart>,
}

/// One image attached to a message.
///
/// A part is either **ready to send** (a `data:` URL, which is what the provider receives) or a
/// **file reference** (a stored session attachment). The request builder inlines file references
/// with [`Message::inline_images`] before the message goes on the wire; a reference that somehow
/// survives to serialization is skipped with a warning rather than sending a malformed part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImagePart {
    /// A ready `data:image/...;base64,...` URL.
    DataUrl(String),
    /// A file on disk (a stored attachment) plus what is known about it. Resolved by the
    /// request builder, which reads the bytes and builds the data URL.
    File {
        /// The image file.
        path: std::path::PathBuf,
        /// The media type the file holds (`image/jpeg`, `image/png`, …).
        media_type: String,
        /// Width in pixels, as the resize reported it. Carried here — rather than re-derived — so
        /// a transcript replay can rebuild the browser's view of an attachment without decoding
        /// the image again.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// The file's size in bytes.
        bytes: u64,
    },
}

impl ImagePart {
    /// A part from a ready data URL.
    pub fn data_url(url: impl Into<String>) -> Self {
        ImagePart::DataUrl(url.into())
    }

    /// A part from a stored file and what is known about it.
    pub fn file(path: impl Into<std::path::PathBuf>, media_type: impl Into<String>, width: u32, height: u32, bytes: u64) -> Self {
        ImagePart::File { path: path.into(), media_type: media_type.into(), width, height, bytes }
    }

    /// The `image_url.url` value this part sends, when it is ready. `None` for a file
    /// reference that has not been inlined yet.
    pub fn url(&self) -> Option<&str> {
        match self {
            ImagePart::DataUrl(url) => Some(url.as_str()),
            ImagePart::File { .. } => None,
        }
    }
}

impl Message {
    /// Inline every [`ImagePart::File`] as a data URL, so the message is ready for the wire.
    ///
    /// Returns `None` when there was nothing to do (the common case: no images, or all of them
    /// already data URLs), so a caller can keep the message untouched instead of rebuilding it.
    /// A file that cannot be read is **dropped** and logged: a missing attachment must not fail
    /// the whole turn, and the text of the message still means what it said.
    pub fn inline_images(&self) -> Option<Message> {
        if !self.images.iter().any(|part| matches!(part, ImagePart::File { .. })) {
            return None;
        }
        let images = self
            .images
            .iter()
            .filter_map(|part| match part {
                ImagePart::DataUrl(url) => Some(ImagePart::DataUrl(url.clone())),
                ImagePart::File { path, media_type, .. } => match std::fs::read(path) {
                    Ok(bytes) => Some(ImagePart::DataUrl(data_url(media_type, &bytes))),
                    Err(err) => {
                        harness_log::warn(
                            "harness-client",
                            format!("dropping unreadable image attachment {}: {err}", path.display()),
                        );
                        None
                    }
                },
            })
            .collect();
        Some(Message { images, ..self.clone() })
    }
}

/// `data:<media type>;base64,<payload>` — the URL form an OpenAI-compatible endpoint accepts for
/// an inline image.
pub fn data_url(media_type: &str, bytes: &[u8]) -> String {
    use base64::Engine;
    let payload = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{media_type};base64,{payload}")
}

impl Serialize for Message {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("role", &self.role)?;

        // The URLs that are ready to send. A `File` part has none until the request builder inlines
        // it, so it is left out here rather than sent as a null URL — and *not* reported: this
        // serializer also renders the session snapshot, whose `messages` legitimately carry file
        // references, so warning here would cry wolf on every browser poll. The wire path checks
        // for un-inlined images itself (`harness-core`), which is where a miss would matter.
        let urls: Vec<&str> = self.images.iter().filter_map(|part| part.url()).collect();

        if urls.is_empty() {
            // The shape every text-only message has always had: `content` is a string, and an
            // absent content is an absent key.
            if let Some(text) = &self.content {
                map.serialize_entry("content", text)?;
            }
        } else {
            // OpenAI's multimodal content array: the text part first (when there is text), then
            // one `image_url` part per image.
            let mut parts: Vec<Value> = Vec::new();
            if let Some(text) = self.content.as_deref().filter(|text| !text.is_empty()) {
                parts.push(serde_json::json!({ "type": "text", "text": text }));
            }
            for url in urls {
                parts.push(serde_json::json!({ "type": "image_url", "image_url": { "url": url } }));
            }
            map.serialize_entry("content", &parts)?;
        }

        if let Some(calls) = &self.tool_calls {
            map.serialize_entry("tool_calls", calls)?;
        }
        if let Some(id) = &self.tool_call_id {
            map.serialize_entry("tool_call_id", id)?;
        }
        if let Some(name) = &self.name {
            map.serialize_entry("name", name)?;
        }
        map.end()
    }
}

impl Message {
    /// A `system` message.
    pub fn system(content: impl Into<String>) -> Self {
        Message { role: "system".into(), content: Some(content.into()), tool_calls: None, tool_call_id: None, name: None, images: Vec::new() }
    }

    /// A `user` message.
    pub fn user(content: impl Into<String>) -> Self {
        Message { role: "user".into(), content: Some(content.into()), tool_calls: None, tool_call_id: None, name: None, images: Vec::new() }
    }

    /// A `user` message carrying images (vision input).
    pub fn user_with_images(content: impl Into<String>, images: Vec<ImagePart>) -> Self {
        Message { role: "user".into(), content: Some(content.into()), tool_calls: None, tool_call_id: None, name: None, images }
    }

    /// This message plus `images` attached.
    pub fn with_images(mut self, images: Vec<ImagePart>) -> Self {
        self.images = images;
        self
    }

    /// An `assistant` message with content and no tool calls.
    pub fn assistant(content: Option<String>) -> Self {
        Message { role: "assistant".into(), content, tool_calls: None, tool_call_id: None, name: None, images: Vec::new() }
    }

    /// An `assistant` message carrying the tool calls the model requested.
    pub fn assistant_tool_calls(tool_calls: Vec<ToolCall>) -> Self {
        Message { role: "assistant".into(), content: None, tool_calls: Some(tool_calls), tool_call_id: None, name: None, images: Vec::new() }
    }

    /// A `tool` result message linking a tool call id to its textual content.
    pub fn tool_result(tool_call_id: &str, content: impl Into<String>) -> Self {
        Message { role: "tool".into(), content: Some(content.into()), tool_calls: None, tool_call_id: Some(tool_call_id.into()), name: None, images: Vec::new() }
    }

    /// A `user` message carrying an attribution `name` (e.g. a goal continuation
    /// prompt, labeled `goal:{id}@{revision}`). The `name` is bookkeeping the
    /// model uses to know which goal's instruction it is acting on.
    pub fn attributed_user(content: impl Into<String>, name: impl Into<String>) -> Self {
        Message { role: "user".into(), content: Some(content.into()), tool_calls: None, tool_call_id: None, name: Some(name.into()), images: Vec::new() }
    }
}

/// A single tool (function) call the model asked the client to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Stable id used to correlate this call with its tool result message.
    pub id: String,

    /// Always `"function"` for OpenAI-compatible endpoints.
    #[serde(rename = "type", default = "tool_call_type")]
    pub kind: String,

    /// The function name and its JSON-encoded arguments string.
    pub function: FunctionCall,
}

/// The name plus JSON-encoded arguments of a requested tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    /// The registered tool's name.
    pub name: String,

    /// Arguments as a JSON string, exactly as the model emitted it.
    pub arguments: String,
}

/// A tool definition sent to the model so it knows a tool is available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Always `"function"`.
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,

    /// The tool's name, description, and JSON-schema parameters.
    pub function: FunctionDefinition,
}

impl ToolDefinition {
    /// The name of the tool this definition exposes to the model.
    pub fn name(&self) -> &str {
        &self.function.name
    }
}

/// The callable shape of a tool: its name, a human description, and the JSON
/// schema describing its arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionDefinition {
    /// The tool's registered name.
    pub name: String,

    /// A plain-language description of what the tool does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// JSON schema (an object) describing the tool's arguments.
    pub parameters: Value,
}

/// The body of a `POST /chat/completions` request.
#[derive(Debug, Clone, Serialize)]
pub struct ChatCompletionRequest {
    /// Which model drives the conversation.
    pub model: String,

    /// The full conversation so far.
    pub messages: Vec<Message>,

    /// Tools made available to the model for this request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,

    /// How the model should pick tools (`"auto"`, `"none"`, or a specific one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,

    /// A cap on the generated tokens, when the caller wants one.
    ///
    /// The agent loop sends none — a turn decides its own length — but compaction's
    /// summarization call is a *bounded* request: it must not spend a whole context window
    /// restating what it is there to compress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,

    /// Whether to stream the response as Server-Sent Events.
    ///
    /// OpenAI-compatible endpoints key off this **body field** (not any query
    /// string) to decide whether to return a stream of `data: {…}` deltas. Only
    /// the streamed request sets it to `Some(true)`; the normal request never
    /// does. This is what makes `stream_completion` actually stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,

    /// Streaming-specific options.
    ///
    /// The important one is `include_usage`: without it a streamed request
    /// carries **no** token counts at all, so the metering layer has no Anchor
    /// to project from. Only the streamed path sets this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
}

/// Options that modify how a streamed completion is produced.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamOptions {
    /// Ask the endpoint to append a final `data:` object carrying `usage`.
    ///
    /// OpenAI-compatible endpoints omit usage from a stream unless this is set;
    /// the trailing object has an **empty** `choices` array, so a decoder must
    /// treat "no choices" as a normal, expected stream event rather than an
    /// error. `serde(default)` keeps it optional on the wire.
    #[serde(default)]
    pub include_usage: bool,
}

impl ChatCompletionRequest {
    /// Build a request for `messages` and `tools` against `model`.
    ///
    /// `stream` defaults to `None` (a normal, non-streaming request). Callers
    /// that want Server-Sent Events set [`ChatCompletionRequest::stream`] to
    /// `Some(true)` before sending.
    pub fn new(model: impl Into<String>, messages: Vec<Message>, tools: Option<Vec<ToolDefinition>>) -> Self {
        ChatCompletionRequest {
            model: model.into(),
            messages,
            tools,
            tool_choice: None,
            max_tokens: None,
            stream: None,
            stream_options: None,
        }
    }
}

/// The non-streaming `POST /chat/completions` response.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ChatCompletionResponse {
    /// A unique id for this completion.
    pub id: String,

    /// `"chat.completion"` for a standard (non-streaming) completion.
    #[serde(default)]
    pub object: String,

    /// The model's choices (usually a single choice, index `0`).
    pub choices: Vec<Choice>,

    /// Optional usage statistics (token counts).
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// One choice within a [`ChatCompletionResponse`].
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Choice {
    /// Index of this choice (0 for the primary choice).
    pub index: usize,

    /// The message produced by the model for this choice.
    pub message: ResponseMessage,

    /// Why the choice ended: `"stop"`, `"length"`, or `"tool_calls"`.
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// The assistant message carried in a [`Choice`].
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ResponseMessage {
    /// Always `"assistant"`.
    pub role: String,

    /// The assistant's text reply, if any (None when returning tool calls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,

    /// Tool calls the model requested, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

impl ResponseMessage {
    /// The final assistant text, if this choice carries content.
    pub fn text(&self) -> Option<&str> {
        self.content.as_deref().filter(|s| !s.is_empty())
    }

    /// The tool calls this choice requested, if any.
    pub fn tool_calls(&self) -> Option<&[ToolCall]> {
        self.tool_calls.as_deref().filter(|v| !v.is_empty())
    }
}

/// Token usage statistics for a completion.
///
/// Carries the four OpenAI token buckets. `cache_read_tokens` /
/// `cache_write_tokens` are the KV-cache accounting the hybrid Anchor-and-Delta
/// metering needs; all four default to `0` so older endpoints that omit them
/// still parse.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    /// KV-cache tokens read by the provider on this request.
    ///
    /// `prompt_cache_hit_tokens` is the name some providers use for the same
    /// bucket, so it is accepted as an alias — without it such a response would
    /// report every cached prompt token as uncached input.
    #[serde(default, alias = "prompt_cache_hit_tokens")]
    pub cache_read_tokens: u64,
    /// KV-cache tokens written by the provider on this request.
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl Usage {
    /// The prompt-side tokens: `input + cache_read + cache_write`.
    pub fn prompt_side(&self) -> u64 {
        self.prompt_tokens + self.cache_read_tokens + self.cache_write_tokens
    }

    /// All tokens the provider reported for this request:
    /// `input + output + cache_read + cache_write`.
    pub fn total(&self) -> u64 {
        self.prompt_side() + self.completion_tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_roles_serialize_correctly() {
        let user = Message::user("hi");
        assert_eq!(serde_json::to_value(&user).unwrap(), serde_json::json!({ "role": "user", "content": "hi" }));

        let tool = Message::tool_result("call_1", "file contents");
        assert_eq!(
            serde_json::to_value(&tool).unwrap(),
            serde_json::json!({ "role": "tool", "tool_call_id": "call_1", "content": "file contents" })
        );
    }

    #[test]
    fn assistant_tool_calls_message_omits_content_but_keeps_calls() {
        let msg = Message::assistant_tool_calls(vec![ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "read_file".into(), arguments: "{\"path\":\"a\"}".into() },
        }]);
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["role"], "assistant");
        assert!(value.get("content").is_none());
        assert_eq!(value["tool_calls"][0]["function"]["name"], "read_file");
    }

    #[test]
    fn tool_definition_defaults_type_field() {
        let def = ToolDefinition {
            kind: "function".into(),
            function: FunctionDefinition {
                name: "read_file".into(),
                description: Some("Read a file".into()),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
            },
        };
        let value = serde_json::to_value(&def).unwrap();
        assert_eq!(value["type"], "function");
        assert_eq!(value["function"]["name"], "read_file");
    }

    #[test]
    fn response_parses_tool_calls_and_final_text() {
        let json = r#"{
            "id": "chatcmpl-x",
            "object": "chat.completion",
            "choices": [
                {"index": 0, "finish_reason": "tool_calls",
                 "message": {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function",
                     "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}}]}}
            ],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        }"#;
        let resp: ChatCompletionResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.id, "chatcmpl-x");
        let calls = resp.choices[0].message.tool_calls().unwrap();
        assert_eq!(calls[0].function.name, "read_file");
        assert_eq!(calls[0].function.arguments, "{\"path\":\"a.txt\"}");

        let json2 = r#"{ "id": "chatcmpl-y", "choices": [ {"index":0, "finish_reason":"stop",
                 "message": {"role":"assistant", "content":"done"}} ] }"#;
        let resp2: ChatCompletionResponse = serde_json::from_str(json2).unwrap();
        assert_eq!(resp2.choices[0].message.text(), Some("done"));
        assert!(resp2.choices[0].message.tool_calls().is_none());
    }

    #[test]
    fn request_serializes_tools() {
        let req = ChatCompletionRequest::new(
            "m",
            vec![Message::user("hi")],
            Some(vec![ToolDefinition {
                kind: "function".into(),
                function: FunctionDefinition {
                    name: "read_file".into(),
                    description: None,
                    parameters: serde_json::json!({ "type": "object" }),
                },
            }]),
        );
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["model"], "m");
        assert_eq!(value["messages"][0]["content"], "hi");
        assert_eq!(value["tools"][0]["function"]["name"], "read_file");
    }

    #[test]
    fn a_text_only_message_keeps_the_shape_it_always_had() {
        // The regression that matters for every non-vision endpoint and for the provider's cached
        // prefix: a message without images must serialize exactly as before — `content` is a
        // *string*, and there is no extra field.
        let value = serde_json::to_value(Message::user("hi")).unwrap();
        assert_eq!(value, serde_json::json!({ "role": "user", "content": "hi" }));

        // An assistant message that only carries tool calls has no `content` key at all.
        let calls = Message::assistant_tool_calls(vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "read".into(), arguments: "{}".into() },
        }]);
        let value = serde_json::to_value(&calls).unwrap();
        assert!(value.get("content").is_none(), "{value}");
        assert_eq!(value["tool_calls"][0]["function"]["name"], "read");

        // A tool result keeps its correlation id.
        let value = serde_json::to_value(Message::tool_result("c1", "contents")).unwrap();
        assert_eq!(value["tool_call_id"], "c1");
        assert_eq!(value["content"], "contents");
    }

    #[test]
    fn a_message_with_images_serializes_as_multimodal_content() {
        // The OpenAI vision shape: `content` becomes an array of parts, text first.
        let message = Message::user_with_images("what is this?", vec![ImagePart::data_url("data:image/jpeg;base64,AAAA")]);
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["role"], "user");
        let parts = value["content"].as_array().expect("an array of parts");
        assert_eq!(parts.len(), 2, "{value}");
        assert_eq!(parts[0], serde_json::json!({ "type": "text", "text": "what is this?" }));
        assert_eq!(parts[1], serde_json::json!({ "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,AAAA" } }));

        // Several images keep their order; an image-only message omits the text part entirely.
        let two = Message::user_with_images("", vec![ImagePart::data_url("data:image/png;base64,AA"), ImagePart::data_url("data:image/png;base64,BB")]);
        let parts = serde_json::to_value(&two).unwrap()["content"].as_array().cloned().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,AA");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,BB");

        // An attribution name still rides along with the parts.
        let named = Message::attributed_user("goal says hi", "goal:g1@1").with_images(vec![ImagePart::data_url("data:image/png;base64,AA")]);
        let value = serde_json::to_value(&named).unwrap();
        assert_eq!(value["name"], "goal:g1@1");
        assert_eq!(value["content"][1]["type"], "image_url");
    }

    #[test]
    fn a_file_attachment_is_inlined_as_a_data_url() {
        // A file reference is what the transcript carries (bytes never go in the log); the request
        // builder inlines it, and that is the shape the provider receives.
        let dir = std::env::temp_dir().join(format!("harness-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, [0x89, b'P', b'N', b'G']).unwrap();

        let message = Message::user("look").with_images(vec![ImagePart::file(&path, "image/png", 4, 4, 4)]);
        // Not ready to send yet: a file part has no URL.
        assert!(message.images[0].url().is_none());

        let inlined = message.inline_images().expect("there was a file to inline");
        let url = inlined.images[0].url().expect("now it is a data URL");
        assert_eq!(url, "data:image/png;base64,iVBORw==", "the bytes are base64-encoded verbatim");

        let parts = serde_json::to_value(&inlined).unwrap()["content"].as_array().cloned().unwrap();
        assert_eq!(parts[1]["image_url"]["url"].as_str().unwrap(), url);

        // A message with nothing to inline is left exactly as it was.
        assert!(Message::user("plain").inline_images().is_none());
        assert!(Message::user("plain").with_images(vec![ImagePart::data_url("data:image/png;base64,AA")]).inline_images().is_none());

        // An unreadable attachment is dropped (the turn continues) rather than failing the request.
        let missing = Message::user("look").with_images(vec![ImagePart::file(dir.join("gone.png"), "image/png", 4, 4, 4)]);
        let inlined = missing.inline_images().expect("it had a file part to attempt");
        assert!(inlined.images.is_empty(), "the missing file is dropped");
        assert_eq!(serde_json::to_value(&inlined).unwrap()["content"], "look", "and the text still goes out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_url_encodes_the_payload_and_the_media_type() {
        assert_eq!(data_url("image/jpeg", &[0xff, 0xd8, 0xff]), "data:image/jpeg;base64,/9j/");
        assert_eq!(data_url("image/png", &[]), "data:image/png;base64,");
    }

    #[test]
    fn a_provider_response_with_string_content_still_deserializes() {
        // The same struct is used in both directions: an assistant reply (string content) must keep
        // parsing after the multimodal support was added.
        let message: Message = serde_json::from_str(r#"{"role":"assistant","content":"hello"}"#).unwrap();
        assert_eq!(message.content.as_deref(), Some("hello"));
        assert!(message.images.is_empty());
    }

    #[test]
    fn max_tokens_is_body_only_and_off_by_default() {
        // The agent loop never sends a generation cap (a turn decides its own length); the
        // compaction summarizer does, and it must land on the wire when set.
        let mut req = ChatCompletionRequest::new("m", vec![Message::user("hi")], None);
        assert_eq!(req.max_tokens, None);
        assert_eq!(serde_json::to_value(&req).unwrap().get("max_tokens"), None);
        req.max_tokens = Some(8192);
        assert_eq!(serde_json::to_value(&req).unwrap()["max_tokens"], serde_json::json!(8192));
    }

    #[test]
    fn stream_field_is_body_only_and_off_by_default() {
        // A normal request omits the field entirely (so the endpoint answers once).
        let req = ChatCompletionRequest::new("m", vec![Message::user("hi")], None);
        assert_eq!(req.stream, None);
        assert_eq!(serde_json::to_value(&req).unwrap().get("stream"), None);

        // The streamed request turns it on, and it serializes onto the wire —
        // this is the body field real OpenAI-compatible endpoints honor.
        let mut req = ChatCompletionRequest::new("m", vec![Message::user("hi")], None);
        req.stream = Some(true);
        assert_eq!(serde_json::to_value(&req).unwrap()["stream"], serde_json::json!(true));
    }

    #[test]
    fn usage_parses_the_cache_hit_field_name() {
        // The cache-read bucket arrives as `prompt_cache_hit_tokens` on the
        // providers that name it that way; without the alias it would be dropped
        // and every cached token counted as uncached.
        let usage: Usage = serde_json::from_str(
            r#"{ "prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11,
                 "prompt_cache_hit_tokens": 4, "prompt_cache_miss_tokens": 6 }"#,
        )
        .unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.cache_read_tokens, 4);
        assert_eq!(usage.cache_write_tokens, 0);
    }

    #[test]
    fn stream_options_request_usage_is_body_only_and_off_by_default() {
        // A normal request omits `stream_options`, so nothing changes for
        // non-streaming callers.
        let req = ChatCompletionRequest::new("m", vec![Message::user("hi")], None);
        assert_eq!(req.stream_options, None);
        assert_eq!(serde_json::to_value(&req).unwrap().get("stream_options"), None);

        // The streamed request asks for usage, and it lands on the wire as the
        // exact shape OpenAI-compatible endpoints expect.
        let mut req = ChatCompletionRequest::new("m", vec![Message::user("hi")], None);
        req.stream = Some(true);
        req.stream_options = Some(StreamOptions { include_usage: true });
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["stream_options"]["include_usage"], serde_json::json!(true));
    }
}
