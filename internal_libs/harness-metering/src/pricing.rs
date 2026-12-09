//! Deterministic, model-free token pricing.
//!
//! These functions price *standalone* nodes — a string, a content block, a
//! message, or the request envelope — purely from their content. They are the
//! heuristic half of the Anchor-and-Delta model (see [`crate::state`]): they give
//! an immediate, provider-independent estimate of a context's size *before* it is
//! sent, so the engine can size the context and react to pressure without waiting
//! for the model to respond.
//!
//! The rules follow the widely used OpenAI char-based approximation:
//!
//! - 1 token ≈ 4 characters (`char`s, not bytes, so multibyte text is fair).
//! - +4 tokens framing per content block, per message role, and per tool call.
//! - An attached image adds a flat [`IMAGE_OVERHEAD`]; the provider's real cost depends on its
//!   own tiling, which the harness does not know, but an image is never free.
//!
//! The functions are total, pure, and side-effect free so the *same* inputs
//! always produce the *same* estimate. That consistency is what makes the
//! Anchor-and-Delta delta cancel the common parts exactly.

use harness_client::api::Message;

/// A 4-character-per-token token count for a string.
///
/// `""` prices to `0`; a 4-character string prices to `1`; 5 characters price to
/// `2`. This is `ceil(chars / 4)` computed with integer arithmetic.
pub fn price_text(s: &str) -> u64 {
    (s.chars().count() as u64 + 3) / 4
}

/// The token overhead attributed to a single attached image.
///
/// The harness sends images as OpenAI multimodal content parts (a user can attach them to a
/// message), so a message's price includes one of these per image. It is a flat, provider-agnostic
/// estimate on purpose: a real vision model's cost depends on its tiling and resizing, which the
/// harness cannot know, while "an image is not free" is exactly what the context meter needs to
/// stay honest.
pub const IMAGE_OVERHEAD: u64 = 85;

/// A content block: its characters priced at 4/char plus 4 tokens framing.
pub fn price_content_block(text: &str) -> u64 {
    price_text(text) + 4
}

/// The framing overhead of a single tool call: its name and arguments priced at
/// 4/char plus 4 tokens for the call's own block framing.
pub fn price_tool_call(call: &harness_client::api::FunctionCall) -> u64 {
    price_text(&call.name) + price_text(&call.arguments) + 4
}

/// The heuristic token price of one chat message:
///
/// - 4 tokens framing for the message role;
/// - a content block (`price_text` + 4) when the message carries content;
/// - one [`IMAGE_OVERHEAD`] per attached image;
/// - one `price_tool_call` per tool call the message carries.
///
/// A message with no content and no tool calls still costs 4 tokens for its role
/// framing, so an otherwise-empty transcript is never priced as zero.
///
/// An image is priced as a flat overhead rather than by its dimensions: the provider's own
/// accounting for a tile-based vision model is not something the harness can compute, and a
/// constant that is in the right order of magnitude is what keeps the context meter honest
/// (an image cannot be free — it occupies the window like anything else).
pub fn price_message(m: &Message) -> u64 {
    let mut total = 4u64; // role framing
    if let Some(content) = &m.content {
        if !content.is_empty() {
            total += price_content_block(content);
        }
    }
    total += IMAGE_OVERHEAD * m.images.len() as u64;
    if let Some(calls) = &m.tool_calls {
        for call in calls {
            total += price_tool_call(&call.function);
        }
    }
    total
}

/// The heuristic token price of the request envelope — the canonical system
/// prompt and the tool schemas — each priced as a content block (4/char) with its
/// own 4-token framing.
pub fn price_envelope(system_prompt: &str, tool_schemas: &str) -> u64 {
    price_content_block(system_prompt) + price_content_block(tool_schemas)
}

/// The heuristic token price of the full prompt-side context: the request
/// envelope plus every visible conversation message in order.
///
/// This is the value the Anchor-and-Delta model tracks. Because it is a pure
/// function of exactly what is sent, re-running it on the anchored context
/// reproduces the anchor estimate, so the delta is zero when nothing changed.
pub fn price_context(system_prompt: &str, tool_schemas: &str, messages: &[Message]) -> u64 {
    price_envelope(system_prompt, tool_schemas)
        + messages.iter().map(price_message).sum::<u64>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_client::api::{FunctionCall, Message, ToolCall};

    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall { id: "c".into(), kind: "function".into(), function: FunctionCall { name: name.into(), arguments: args.into() } }
    }

    #[test]
    fn text_is_four_chars_per_token_ceil() {
        assert_eq!(price_text(""), 0);
        assert_eq!(price_text("abcd"), 1);
        assert_eq!(price_text("abcde"), 2);
        assert_eq!(price_text("abcdefgh"), 2);
        assert_eq!(price_text("abcdefghi"), 3);
        // Multibyte characters count as characters, not bytes.
        assert_eq!(price_text("héllo"), 2); // 5 chars
    }

    #[test]
    fn an_attached_image_costs_its_overhead() {
        // An image is not free: it occupies the window like anything else, and the meter has to
        // say so or the context bar lies about what the next request will send.
        let plain = Message::user("hello");
        let one = Message::user("hello").with_images(vec![harness_client::api::ImagePart::data_url("data:image/png;base64,AA")]);
        let two = Message::user("hello").with_images(vec![
            harness_client::api::ImagePart::data_url("data:image/png;base64,AA"),
            harness_client::api::ImagePart::data_url("data:image/png;base64,BB"),
        ]);
        assert_eq!(price_message(&one), price_message(&plain) + IMAGE_OVERHEAD);
        assert_eq!(price_message(&two), price_message(&plain) + 2 * IMAGE_OVERHEAD);
        // A file reference (not yet inlined) is priced the same: the cost is the image, not the
        // representation.
        let referenced = Message::user("hello").with_images(vec![harness_client::api::ImagePart::file("/tmp/x.png", "image/png", 10, 10, 1)]);
        assert_eq!(price_message(&referenced), price_message(&plain) + IMAGE_OVERHEAD);
    }

    #[test]
    fn content_block_adds_four_token_overhead() {
        assert_eq!(price_content_block("abcd"), 1 + 4);
        assert_eq!(price_content_block(""), 0 + 4);
    }

    #[test]
    fn message_prices_role_content_and_tool_calls() {
        // Role framing only.
        assert_eq!(price_message(&Message::assistant(None)), 4);
        // Role + one content block.
        assert_eq!(price_message(&Message::user("abcd")), 4 + (1 + 4));
        // Role + one tool call. `read_file` (9 chars -> 3 tokens) + "{}" (2
        // chars -> 1 token) + 4 tokens call framing = 8; role framing = 4.
        let m = Message::assistant_tool_calls(vec![call("read_file", "{}")]);
        assert_eq!(price_message(&m), 4 + 8);
    }

    #[test]
    fn empty_message_still_costs_role_framing() {
        assert_eq!(price_message(&Message::assistant(Some(String::new()))), 4);
    }

    #[test]
    fn envelope_prices_prompt_and_schemas_each_with_framing() {
        assert_eq!(price_envelope("abcd", "wxyz"), (1 + 4) + (1 + 4));
    }

    #[test]
    fn context_sums_envelope_and_messages() {
        let system = "You are helpful.";
        let schemas = "[]";
        let messages = vec![Message::user("hello"), Message::assistant(Some("hi there".into()))];
        let expected = price_envelope(system, schemas) + price_message(&Message::user("hello")) + price_message(&Message::assistant(Some("hi there".into())));
        assert_eq!(price_context(system, schemas, &messages), expected);
    }

    #[test]
    fn context_pricing_is_deterministic() {
        // Same inputs always yield the same price — the property Anchor-and-Delta
        // relies on to cancel the common parts of the delta.
        let system = "system";
        let schemas = "schemas";
        let messages = vec![Message::user("q"), Message::assistant(Some("a".into())), Message::tool_result("c1", "result")];
        let a = price_context(system, schemas, &messages);
        let b = price_context(system, schemas, &messages);
        assert_eq!(a, b);
    }
}
