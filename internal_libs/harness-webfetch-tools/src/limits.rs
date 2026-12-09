//! The deployment's fetch policy: every bound the model must not be able to move.
//!
//! The model-facing schema has exactly one argument (`url`). Timeouts, byte caps, character
//! caps, the redirect budget and the user agent are *deployment* settings, resolved by
//! `harness-config` (flag → environment → config file) and handed to the tool at registration
//! time. Letting a model ask for a longer timeout or a bigger body would turn one tool call into
//! an unbounded token and bandwidth expenditure — and would make the system prompt unstable
//! across turns, which costs the KV cache.
//!
//! [`FetchLimits::default`] is the deployment the spec describes (30 s, 5 MB, 100k body chars,
//! 200k output chars, 5 redirects, 512 nesting levels).

use std::time::Duration;

/// The `Accept` header every fetch sends: HTML first, then plain text and the structured text
/// types a documentation page commonly redirects to, and a wildcard last.
pub const ACCEPT_HEADER: &str = "text/html, application/xhtml+xml, text/plain, text/markdown, application/json;q=0.9, */*;q=0.1";

/// The product identifier sent as `User-Agent`. Never the host's own agent, never a browser's:
/// the fetch is anonymous, and an operator should be able to recognize it in their logs.
pub const DEFAULT_USER_AGENT: &str = "Harness-WebFetch/1.0";

/// The default tool-call budget, in milliseconds (spec §6: `fetchTimeoutMs`).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// The default cap on the formatted result handed to the model, in characters.
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 200_000;
/// The default cap on the raw response body, in bytes (5 MB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 5_000_000;
/// The default cap on the decoded body, in characters, before conversion.
pub const DEFAULT_MAX_BODY_CHARS: usize = 100_000;
/// The default redirect budget (same-origin hops only).
pub const DEFAULT_MAX_REDIRECTS: usize = 5;
/// The default maximum URL length, in characters.
pub const DEFAULT_MAX_URL_CHARS: usize = 2_048;
/// The default nesting ceiling: deeper markup is omitted rather than converted (spec §4.3).
pub const DEFAULT_MAX_NESTING_DEPTH: usize = 512;

/// The bounds one fetch runs under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchLimits {
    /// The whole tool call's deadline (the fetch is aborted when it elapses).
    pub timeout: Duration,
    /// The longest accepted URL, in characters.
    pub max_url_chars: usize,
    /// The cap on the formatted result handed to the model, in characters.
    pub max_output_chars: usize,
    /// The cap on the raw response body, in bytes; reading stops there.
    pub max_response_bytes: usize,
    /// The cap on the decoded body, in characters, before markdown conversion.
    pub max_body_chars: usize,
    /// How many same-origin redirect hops are followed.
    pub max_redirects: usize,
    /// Markup nested deeper than this is omitted instead of converted.
    pub max_nesting_depth: usize,
    /// The `User-Agent` sent on every request.
    pub user_agent: String,
}

impl Default for FetchLimits {
    fn default() -> Self {
        FetchLimits {
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            max_url_chars: DEFAULT_MAX_URL_CHARS,
            max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_body_chars: DEFAULT_MAX_BODY_CHARS,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_nesting_depth: DEFAULT_MAX_NESTING_DEPTH,
            user_agent: DEFAULT_USER_AGENT.to_string(),
        }
    }
}

impl FetchLimits {
    /// The same limits with a different deadline (the deployment resolver's job).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The same limits with a different output cap.
    pub fn with_max_output_chars(mut self, chars: usize) -> Self {
        self.max_output_chars = chars;
        self
    }

    /// The same limits with a different user agent.
    pub fn with_user_agent(mut self, agent: impl Into<String>) -> Self {
        self.user_agent = agent.into();
        self
    }
}
