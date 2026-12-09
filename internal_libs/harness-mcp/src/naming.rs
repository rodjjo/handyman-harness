//! Deterministic public tool names (spec §4).
//!
//! Two servers that both publish `search` must coexist, and no model provider may see a tool
//! name it will reject. Both fall out of one function:
//!
//! ```text
//! mcp__<serverName>__<rawToolName>
//! ```
//!
//! and, when that would exceed the 64-character ceiling every provider enforces, a
//! deterministic shortening that ends in a 12-character SHA-256 identity hash of the
//! **original** `(serverName, rawName)` pair — so two long names that truncate to the same
//! prefix still get different public names.

use sha2::{Digest, Sha256};

/// The literal that marks a tool as bridged (spec §4.1).
pub const TOOL_PREFIX: &str = "mcp__";
/// The ceiling every supported provider enforces on a function name.
pub const MAX_TOOL_NAME: usize = 64;
/// How many hex characters of the identity hash are appended when shortening.
pub const HASH_LEN: usize = 12;

/// The public name of one remote tool (spec §4.1 and §4.2).
///
/// The raw name is sanitized first (every character outside `[A-Za-z0-9_-]` becomes `_`), so a
/// server that publishes `search/issues` gets a name the provider accepts rather than a
/// rejected request.
pub fn public_tool_name(server_name: &str, raw_name: &str) -> String {
    let server = sanitize(server_name);
    let raw = sanitize(raw_name);
    let compound = format!("{TOOL_PREFIX}{server}__{raw}");
    if compound.len() <= MAX_TOOL_NAME {
        return compound;
    }
    // The hash identifies the *original* pair, not the truncated form: two different long
    // names that happen to share a prefix must not collide after shortening.
    let hash = identity_hash(server_name.trim(), raw_name);
    let head = format!("{TOOL_PREFIX}{server}__");
    // `head` is at most `5 + 32 + 2 = 39` characters (a serverName is capped at 32), so this
    // budget is always positive; the guard keeps the function total rather than panicking if
    // that ever stops being true.
    let budget = MAX_TOOL_NAME.saturating_sub(head.len() + 1 + HASH_LEN);
    let kept: String = raw.chars().take(budget).collect();
    format!("{head}{kept}_{hash}")
}

/// The 12-character identity hash of a `(serverName, rawName)` pair.
pub fn identity_hash(server_name: &str, raw_name: &str) -> String {
    let mut hasher = Sha256::new();
    // A separator that cannot appear in either half, so ("ab", "c") and ("a", "bc") differ.
    hasher.update(server_name.as_bytes());
    hasher.update([0u8]);
    hasher.update(raw_name.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(HASH_LEN);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
        if out.len() >= HASH_LEN {
            break;
        }
    }
    out.truncate(HASH_LEN);
    out
}

/// Replace every character outside `[A-Za-z0-9_-]` with `_` (spec §4.2 rule 1).
///
/// An empty result becomes `_`, so a call to [`public_tool_name`] can never produce a name
/// that ends in the separator.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' })
        .collect();
    if cleaned.is_empty() { "_".to_string() } else { cleaned }
}

/// Whether a name is already a valid public tool name (used to keep the bridge's own
/// registrations out of the model's namespace by accident).
pub fn is_public_tool_name(name: &str) -> bool {
    name.starts_with(TOOL_PREFIX)
}

/// The server namespace a bridged tool name carries, when it carries one.
///
/// The bridge reads this to attribute a pending/completed tool call to its server (the UI's
/// origin tag), and the runtime uses it to unregister a server's tools as a set.
pub fn server_of(public_name: &str) -> Option<&str> {
    let rest = public_name.strip_prefix(TOOL_PREFIX)?;
    let (server, _tool) = rest.split_once("__")?;
    if server.is_empty() { None } else { Some(server) }
}
