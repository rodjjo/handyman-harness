//! Streaming chat completion over Server-Sent Events (SSE).
//!
//! OpenAI-compatible endpoints support `stream: true`, which returns a sequence
//! of `data: {…}` SSE lines instead of one JSON document. Each line is a small
//! *delta*: a slice of assistant text, a slice of thinking/reasoning, or a slice
//! of a tool call. [`CompletionStream`] decodes those lines and yields
//! [`StreamChunk`]s, accumulating partial tool calls until the choice finishes.
//!
//! The harness core drives this stream and forwards each chunk to the front end
//! so thinking and normal content can be rendered live, with flags that tell the
//! client which kind of chunk it is.

use crate::api::{
    ChatCompletionRequest, FunctionCall, Message, StreamOptions, ToolCall, ToolDefinition, Usage,
};
use crate::client::ClientError;

use bytes::Bytes;
use futures::Stream;
use serde_json::Value;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::task::{Context, Poll};

/// A decoded chunk of a streamed chat completion.
///
/// These map 1:1 to the events the core forwards to the front end, so the flags
/// the UI relies on (thinking vs. normal content) are preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamChunk {
    /// A piece of normal assistant text (partial). The front end renders it as
    /// the assistant's reply.
    Content(String),

    /// A piece of thinking / reasoning text (partial). The front end renders it
    /// inside a "thinking" block, flagged as such.
    Thinking(String),

    /// A partial tool-call fragment for the tool call at `index`. At most one of
    /// `id` / `name` / `arguments` is `Some` per delta (whichever the model sent).
    ToolCall {
        /// The index of the tool call within this assistant turn.
        index: usize,
        /// The tool-call id, when this delta carries one.
        id: Option<String>,
        /// The function name, when this delta carries one.
        name: Option<String>,
        /// The incremental JSON-argument fragment, when present.
        arguments: Option<String>,
    },

    /// The choice finished. `finish_reason` is always set. `tool_calls` is
    /// `Some` when the model ended by requesting tool calls; otherwise the turn
    /// ended with plain content. `usage` is the provider's token usage for the
    /// request (OpenAI streams a trailing `data:` carrying it), captured so the
    /// core loop can anchor metering on the streamed path.
    Finish {
        index: usize,
        finish_reason: Option<String>,
        /// The final assistant content, present only when it was **not**
        /// streamed as `Content` deltas (so the core does not double count).
        content: Option<String>,
        /// The assembled tool calls, if the turn ended by requesting them.
        tool_calls: Option<Vec<ToolCall>>,
        /// The provider token usage for the request, if the stream carried it.
        usage: Option<Usage>,
    },

    /// The stream reached its end (`[DONE]`).
    Done,

    /// A transport or parsing error.
    Error(String),
}

/// An accumulated, partial tool call being assembled across deltas.
#[derive(Default)]
struct PartialToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// A finish that is held back until the provider's trailing usage arrives.
///
/// OpenAI-compatible endpoints emit the `finish_reason` chunk **before** the
/// usage-only chunk, so a `Finish` reported the instant `finish_reason` is seen
/// would always carry `usage: None` — and the metering Anchor would be lost.
/// The decoder therefore stashes the assembled finish here and releases it when
/// the usage chunk (or the end of the stream, if the endpoint reports no usage)
/// arrives.
struct PendingFinish {
    index: usize,
    finish_reason: Option<String>,
    content: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
}

impl PendingFinish {
    /// Release the held-back finish as a [`StreamChunk::Finish`], attaching the
    /// usage captured so far.
    fn into_chunk(self, usage: Option<Usage>) -> StreamChunk {
        StreamChunk::Finish {
            index: self.index,
            finish_reason: self.finish_reason,
            content: self.content,
            tool_calls: self.tool_calls,
            usage,
        }
    }
}

/// A decoded SSE chat-completion stream.
///
/// Created by [`OpenAiClient::stream_completion`](crate::OpenAiClient::stream_completion).
/// It owns the underlying byte stream plus the tool-call accumulator, and yields
/// [`StreamChunk`]s until the choice finishes.
pub struct CompletionStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    /// Buffer of bytes not yet split into complete SSE lines.
    buffer: String,
    /// Partial tool calls keyed by their index, accumulated across deltas.
    tool_calls: BTreeMap<usize, PartialToolCall>,
    /// Whether any `Content` chunk was emitted (so the finish chunk's content is
    /// only reported when it was not otherwise streamed).
    seen_content: bool,
    /// Set once the stream is fully consumed (`[DONE]` or transport end).
    done: bool,
    /// The provider token usage, captured from the trailing `data:` object.
    usage: Option<Usage>,
    /// A finish held back so the trailing usage chunk can be attached to it.
    pending_finish: Option<PendingFinish>,
}

impl CompletionStream {
    /// Start a streamed chat-completion request and begin decoding it.
    ///
    /// `tools` defaults to the client's registered tools (resolved by the
    /// caller) when `None`. The request is sent with `stream: true` in the body
    /// (the field real OpenAI-compatible endpoints honor) and the SSE body is
    /// returned as a [`CompletionStream`].
    ///
    /// The request also sets `stream_options.include_usage`, which is the only
    /// way to get token counts on the streamed path: without it endpoints omit
    /// usage entirely and the metering Anchor is never established.
    ///
    /// `max_tokens` is the generation budget for this one request, when the
    /// caller has one (compaction's summarization call does; the agent loop does
    /// not). It is sent as the request's `max_tokens`.
    ///
    /// `auth` is the `Authorization` header value for the provider, already resolved (see
    /// `OpenAiClient::auth_header`): `None` leaves the request unauthenticated.
    pub async fn connect(
        http: &reqwest::Client,
        base_url: &str,
        auth: Option<String>,
        model: &str,
        messages: &[Message],
        tools: Option<Vec<ToolDefinition>>,
        max_tokens: Option<u64>,
    ) -> Result<Self, ClientError> {
        // Streaming is enabled by the `"stream": true` **body field**, which
        // every OpenAI-compatible endpoint honors. There is deliberately no
        // `?stream=true` query parameter: real endpoints ignore it and then
        // answer with a single non-streaming JSON document, which the SSE
        // decoder would misread and silently drop — leaving a turn with no
        // visible reply.
        let body = stream_request_body(model, messages, tools, max_tokens);

        let mut request = http
            .post(format!("{}/chat/completions", base_url.trim_end_matches('/')))
            .header("accept", "text/event-stream");
        if let Some(auth) = auth {
            request = request.header("authorization", auth);
        }
        let resp = request.json(&body).send().await?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            // A 400 overflow is meaningful on the streamed path too, so surface it
            // as a `ContextOverflow` the compaction engine can recover from.
            if crate::client::is_context_overflow_status(status.as_u16(), &text) {
                return Err(ClientError::ContextOverflow(status.as_u16(), text));
            }
            return Err(ClientError::AgentStatus(status.as_u16(), text));
        }

        Ok(CompletionStream {
            inner: Box::pin(resp.bytes_stream()),
            buffer: String::with_capacity(1024),
            tool_calls: BTreeMap::new(),
            seen_content: false,
            done: false,
            usage: None,
            pending_finish: None,
        })
    }

    /// The provider token usage captured from the stream's trailing `data:`
    /// object, if the endpoint reported one. This is how the streamed path (the
    /// one `harness-core` actually drives) surfaces usage for the Anchor.
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }
}

/// The body one streamed request sends: `stream: true`, the usage opt-in, and — when the caller
/// has one — the generation budget.
///
/// Pure, and separate from [`CompletionStream::connect`] so the wire shape is testable without a
/// server. The budget matters: compaction's summarization call streams *and* must stay inside the
/// policy's `max_tokens`, and it would be easy for a later change to the streaming path to quietly
/// drop it.
fn stream_request_body(model: &str, messages: &[Message], tools: Option<Vec<ToolDefinition>>, max_tokens: Option<u64>) -> ChatCompletionRequest {
    let mut body = ChatCompletionRequest::new(model.to_string(), messages.to_vec(), tools);
    body.max_tokens = max_tokens;
    // Ask for the trailing usage object. This must accompany `stream: true` on the same request;
    // it is not a connection-level option.
    body.stream = Some(true);
    body.stream_options = Some(StreamOptions { include_usage: true });
    body
}

/// Extract one complete SSE line from `buffer`, returning it without the trailing
/// newline. Returns `None` when the buffer holds no full line yet.
fn pop_line(buffer: &mut String) -> Option<String> {
    let pos = buffer.find('\n')?;
    let mut line: String = buffer.drain(..=pos).collect();
    if line.ends_with('\r') {
        line.pop();
    }
    Some(line)
}

impl Stream for CompletionStream {
    type Item = Result<StreamChunk, ClientError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            // Drain any complete lines already buffered.
            while let Some(line) = pop_line(&mut this.buffer) {
                match this.decode_line(&line) {
                    Ok(Some(chunk)) => return Poll::Ready(Some(Ok(chunk))),
                    Ok(None) => continue,
                    Err(e) => return Poll::Ready(Some(Err(e))),
                }
            }

            if this.done {
                return Poll::Ready(None);
            }

            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    // Transport closed; flush any trailing buffered line.
                    this.done = true;
                    if let Some(line) = pop_line(&mut this.buffer) {
                        match this.decode_line(&line) {
                            Ok(Some(chunk)) => return Poll::Ready(Some(Ok(chunk))),
                            // A held-back finish is released below rather than
                            // dropped when the trailing line produced no chunk.
                            Ok(None) => {}
                            Err(e) => return Poll::Ready(Some(Err(e))),
                        }
                    }
                    // If the endpoint closed without ever sending the usage
                    // object, still release the finish so the turn can end.
                    if let Some(pending) = this.pending_finish.take() {
                        let chunk = pending.into_chunk(this.usage.clone());
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Ok(bytes))) => {
                    this.buffer.push_str(&String::from_utf8_lossy(&bytes));
                    // loop back to drain the freshly buffered lines
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(ClientError::Http(e))));
                }
            }
        }
    }
}

impl CompletionStream {
    /// Decode one SSE line into an optional chunk. `None` means "nothing to
    /// emit" (blank line, comment, or handled internally).
    fn decode_line(&mut self, line: &str) -> Result<Option<StreamChunk>, ClientError> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return Ok(None);
        }

        let payload = trimmed
            .strip_prefix("data:")
            .unwrap_or(trimmed)
            .trim();

        if payload == "[DONE]" {
            self.done = true;
            // Release a finish held back for a usage object that never came, so
            // the core still sees the round end.
            if let Some(pending) = self.pending_finish.take() {
                return Ok(Some(pending.into_chunk(self.usage.clone())));
            }
            return Ok(Some(StreamChunk::Done));
        }

        let value: Value = serde_json::from_str(payload).map_err(ClientError::Json)?;
        self.apply_value(value)
    }

    /// Apply a decoded JSON object, accumulating tool calls and reporting a
    /// finish when the choice ends.
    fn apply_value(&mut self, value: Value) -> Result<Option<StreamChunk>, ClientError> {
        // The provider streams a trailing `data:` object carrying `usage`. Capture
        // it here so the Finish chunk (and `CompletionStream::usage`) can surface
        // the Anchor's exact token counts on the streamed path. Endpoints differ on
        // where it rides: some append a `choices: []` trailer, others put it on the
        // `finish_reason` chunk itself. Chunks that carry `"usage": null` (the
        // deltas, on the providers that send it on every one) must not count as
        // "has usage", or a finish would be released before the real counts arrive.
        let carried_usage = match value.get("usage") {
            Some(raw) if !raw.is_null() => {
                self.usage = serde_json::from_value(raw.clone()).ok();
                self.usage.is_some()
            }
            _ => false,
        };

        // A chunk with an **empty** `choices` array is not an error: it is the
        // usage-only trailer an endpoint appends when `include_usage` is set. It
        // is the moment the held-back finish can finally be released with its
        // usage attached.
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            if let Some(pending) = self.pending_finish.take() {
                return Ok(Some(pending.into_chunk(self.usage.clone())));
            }
            if carried_usage {
                return Ok(None);
            }
            // No choice and no usage: a malformed or error body answered on the
            // stream path. Keep surfacing it instead of silently ending the turn.
            return Err(ClientError::EmptyResponse(String::new()));
        };

        // Delta: content / thinking / tool-call fragments.
        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    self.seen_content = true;
                    return Ok(Some(StreamChunk::Content(text.to_string())));
                }
            }

            let reasoning = delta.get("reasoning").or_else(|| delta.get("reasoning_content"));
            if let Some(text) = reasoning.and_then(Value::as_str) {
                if !text.is_empty() {
                    return Ok(Some(StreamChunk::Thinking(text.to_string())));
                }
            }

            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let id = call.get("id").and_then(Value::as_str).map(str::to_string);
                    let name = call
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let arguments = call
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .map(str::to_string);

                    let part = self.tool_calls.entry(index).or_insert_with(PartialToolCall::default);
                    if let Some(ref id) = id {
                        part.id = Some(id.clone());
                    }
                    if let Some(ref name) = name {
                        part.name = Some(name.clone());
                    }
                    if let Some(ref arguments) = arguments {
                        part.arguments.push_str(arguments);
                    }

                    return Ok(Some(StreamChunk::ToolCall { index, id, name, arguments }));
                }
            }
        }

        // Finish: the choice ended. Assemble the accumulated tool calls.
        if let Some(finish_reason) = choice.get("finish_reason").and_then(Value::as_str) {
            let index = choice.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let content = if self.seen_content {
                None
            } else {
                choice
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };

            // `tool_calls` is keyed by index in a `BTreeMap`, so iterating yields
            // the calls already in ascending tool-call order.
            let taken = std::mem::take(&mut self.tool_calls);
            let calls: Vec<ToolCall> = taken
                .into_iter()
                .map(|(_index, part)| ToolCall {
                    id: part.id.unwrap_or_default(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: part.name.unwrap_or_default(),
                        arguments: part.arguments,
                    },
                })
                .collect();
            let tool_calls = if calls.is_empty() { None } else { Some(calls) };

            let pending = PendingFinish {
                index,
                finish_reason: Some(finish_reason.to_string()),
                content,
                tool_calls,
            };

            // If this same object already carried usage, there is nothing to wait
            // for — emit it now. Otherwise hold it back: the usage-only trailer
            // follows, and only then is the Anchor known.
            if carried_usage {
                return Ok(Some(pending.into_chunk(self.usage.clone())));
            }
            self.pending_finish = Some(pending);
            return Ok(None);
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use serde_json::json;

    /// Build a stream with no inner data — only `apply_value` is exercised here.
    fn stream() -> CompletionStream {
        CompletionStream {
            inner: Box::pin(stream::empty()),
            buffer: String::new(),
            tool_calls: BTreeMap::new(),
            seen_content: false,
            done: false,
            usage: None,
            pending_finish: None,
        }
    }

    #[test]
    fn a_streamed_request_keeps_its_generation_budget() {
        // Compaction streams the summarization call *and* must stay inside the policy's budget;
        // the streaming path is the one that could quietly forget `max_tokens`.
        let messages = vec![Message::user("summarize this")];
        let body = stream_request_body("m", &messages, Some(Vec::new()), Some(8192));
        let json = serde_json::to_value(&body).expect("serializes");
        assert_eq!(json["max_tokens"], serde_json::json!(8192));
        assert_eq!(json["stream"], serde_json::json!(true));
        assert_eq!(json["stream_options"]["include_usage"], serde_json::json!(true));
        assert_eq!(json["model"], "m");
        assert_eq!(json["messages"][0]["role"], "user");
        // The agent loop's ordinary requests carry no budget, and must not grow one.
        let unbudgeted = serde_json::to_value(stream_request_body("m", &messages, None, None)).expect("serializes");
        assert!(unbudgeted.get("max_tokens").is_none(), "off by default: {unbudgeted}");
    }

    #[test]
    fn finish_captures_provider_usage() {        let mut s = stream();
        // Usage arrives on the same object as the finish (some endpoints do this).
        let value = json!({
            "choices": [ { "index": 0, "finish_reason": "stop",
                "message": { "role": "assistant", "content": "done" } } ],
            "usage": { "prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13,
                "cache_read_tokens": 4, "cache_write_tokens": 1 } }
        );
        let chunk = s.apply_value(value).unwrap().unwrap();
        match chunk {
            StreamChunk::Finish { usage, .. } => {
                let u = usage.expect("usage on Finish");
                assert_eq!(u.prompt_tokens, 10);
                assert_eq!(u.cache_read_tokens, 4);
                assert_eq!(u.cache_write_tokens, 1);
                assert_eq!(u.completion_tokens, 3);
                assert_eq!(u.prompt_side(), 15);
                assert_eq!(u.total(), 18);
            }
            other => panic!("expected Finish, got {other:?}"),
        }
        // The stream caches it for `CompletionStream::usage()`.
        assert_eq!(s.usage().unwrap().cache_read_tokens, 4);
    }

    #[test]
    fn finish_without_usage_is_held_until_the_stream_ends() {
        let mut s = stream();
        let finish = json!({ "choices": [ { "index": 0, "finish_reason": "stop",
            "message": { "role": "assistant", "content": "done" } } ] });
        // The finish alone emits nothing: it is held back for the usage trailer.
        assert!(s.apply_value(finish).unwrap().is_none());
        assert!(s.pending_finish.is_some());
        assert!(s.usage().is_none());

        // `[DONE]` releases it (with no usage, because the endpoint sent none).
        let chunk = s.decode_line("data: [DONE]").unwrap().unwrap();
        assert!(matches!(chunk, StreamChunk::Finish { usage: None, .. }));
        assert!(s.pending_finish.is_none());
    }

    #[test]
    fn trailing_usage_object_releases_the_held_finish_with_usage() {
        let mut s = stream();
        // Exactly the ordering a real endpoint uses with `include_usage`: the
        // `finish_reason` chunk first, then a usage-only chunk with no choices.
        let finish = json!({ "choices": [ { "index": 0, "finish_reason": "stop",
            "delta": {} } ] });
        assert!(s.apply_value(finish).unwrap().is_none());

        let usage = json!({
            "choices": [],
            "usage": { "prompt_tokens": 16, "completion_tokens": 37, "total_tokens": 53 }
        });
        let chunk = s.apply_value(usage).unwrap().expect("released finish");
        match chunk {
            StreamChunk::Finish { usage, .. } => {
                let u = usage.expect("usage attached to the released finish");
                assert_eq!(u.prompt_tokens, 16);
                assert_eq!(u.completion_tokens, 37);
                assert_eq!(u.total(), 53);
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn usage_on_the_finish_chunk_is_seen_even_after_null_usage_deltas() {
        // Some providers send `"usage": null` on every delta and the real object on the
        // `finish_reason` chunk itself (no separate `choices: []` trailer). A null
        // usage must not count as "carried usage", or the finish would be released
        // with no counts.
        let mut s = stream();
        let delta = json!({ "choices": [ { "index": 0, "delta": { "content": "Hi" }, "usage": null } ] });
        assert!(matches!(s.apply_value(delta).unwrap(), Some(StreamChunk::Content(_))));
        assert!(s.usage().is_none());

        let finish = json!({
            "choices": [ { "index": 0, "delta": {}, "finish_reason": "stop" } ],
            "usage": { "prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11,
                       "prompt_cache_hit_tokens": 4, "prompt_cache_miss_tokens": 6 }
        });
        let chunk = s.apply_value(finish).unwrap().expect("finish released immediately");
        match chunk {
            StreamChunk::Finish { usage, .. } => {
                let u = usage.expect("usage on the finish chunk");
                assert_eq!(u.prompt_tokens, 10);
                assert_eq!(u.completion_tokens, 1);
                assert_eq!(u.cache_read_tokens, 4, "prompt_cache_hit_tokens maps to cache_read");
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn usage_only_chunk_without_a_pending_finish_is_not_an_error() {
        // A bare usage trailer (or keep-alive) must not surface as
        // `EmptyResponse` — that was the bug that made the streamed metering
        // path unusable once usage was requested.
        let mut s = stream();
        let usage = json!({ "choices": [], "usage": { "prompt_tokens": 1, "total_tokens": 1 } });
        assert!(s.apply_value(usage).unwrap().is_none());
        assert_eq!(s.usage().unwrap().prompt_tokens, 1);
    }

    #[test]
    fn no_choices_and_no_usage_is_still_an_error() {
        // Tightening the empty-choices handling must not hide a malformed/error
        // body: with neither a choice nor usage there is nothing to report.
        let mut s = stream();
        let err = s.apply_value(json!({ "error": { "message": "boom" } })).unwrap_err();
        assert!(matches!(err, ClientError::EmptyResponse(_)), "got {err:?}");
    }
}
