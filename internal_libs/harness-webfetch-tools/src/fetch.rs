//! The web capability seam: what the `web_fetch` tool needs from a transport, and nothing more.
//!
//! The tool and the transport are deliberately two things (spec §1.1). The tool owns what the
//! *model* sees — validation, the untrusted banner, the citation header, the truncation footer —
//! and the [`WebFetcher`] owns the network: DNS pre-flight, the public-address policy, the
//! pinned sockets, redirects, caps and decoding. A deployment can therefore replace the
//! transport (a test stub, a caching proxy, an air-gapped relay) without touching the tool, and
//! the tool stays registered across a transport's reinitialization.
//!
//! Errors are values, not panics: a blocked destination, a missing content type, a redirect that
//! left the origin and a timeout are all sentences the model is meant to read and act on.

use std::future::Future;
use std::pin::Pin;

use reqwest::Url;

use crate::limits::FetchLimits;
use crate::url_guard::UrlRejection;

/// A completed fetch: what the transport got back, decoded and converted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// The HTTP status the final response carried (2xx, 3xx-after-following, 4xx, 5xx — all of
    /// them are *results*; a 404 is resource state, never a tool failure).
    pub status: u16,
    /// The URL that actually answered, after same-origin redirects.
    pub final_url: Url,
    /// The decoded body: Markdown when it was HTML, the text itself otherwise.
    pub body: String,
    /// Whether a byte, character or nesting cap cut the body short.
    pub truncated: bool,
    /// Whether HTML conversion was skipped because the markup nested deeper than the ceiling
    /// (`body` is then the omission marker rather than page text).
    pub omitted: bool,
}

/// Why a fetch did not produce a body. Every variant maps to one sentence the model reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The URL itself, or an address it resolved to, is refused (the SSRF policy).
    Blocked(UrlRejection),
    /// The hostname resolved to nothing at all.
    NoAddresses { host: String },
    /// The response body is not a text type the harness will hand to a model.
    UnsupportedContentType { content_type: String },
    /// The response declared no `Content-Type`.
    MissingContentType,
    /// The body's charset label is not one the decoder knows.
    UnsupportedCharset { charset: String },
    /// The deployment's redirect budget was exhausted.
    TooManyRedirects { max: usize },
    /// A redirect pointed somewhere else; the model must fetch that origin explicitly so it
    /// undergoes its own address validation.
    CrossOriginRedirect { from: Url, to: Url },
    /// The tool call's deadline elapsed.
    Timeout { millis: u64 },
    /// Anything else the transport surfaced (DNS, TLS, connection, protocol).
    Transport { message: String },
}

impl FetchError {
    /// The sentence the model reads. Deliberately specific: the model's correct response is to
    /// change the URL or give up, and it cannot choose without knowing what happened.
    pub fn message(&self) -> String {
        match self {
            FetchError::Blocked(rejection) => rejection.message(),
            FetchError::NoAddresses { host } => format!("hostname \"{host}\" resolved to no addresses"),
            FetchError::UnsupportedContentType { content_type } => {
                format!("unsupported content type \"{content_type}\" (only html and text bodies are supported)")
            }
            FetchError::MissingContentType => "response missing Content-Type header".to_string(),
            FetchError::UnsupportedCharset { charset } => format!("unsupported charset \"{charset}\""),
            FetchError::TooManyRedirects { max } => format!("maximum redirect limit of {max} exceeded"),
            FetchError::CrossOriginRedirect { from, to } => format!(
                "cross-origin redirect from {from} to {to} blocked. Call web_fetch directly with the new URL."
            ),
            FetchError::Timeout { millis } => format!("fetch timed out after {millis}ms"),
            FetchError::Transport { message } => format!("web request failed: {message}"),
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for FetchError {}

/// The transport seam. Implementations must not resolve a name the guard has not validated.
pub trait WebFetcher: Send + Sync {
    /// Fetch one already-validated URL.
    fn fetch(&self, url: Url) -> Pin<Box<dyn Future<Output = Result<Fetched, FetchError>> + Send>>;
}

/// A fetch policy: the transport, its bounds, and nothing else.
///
/// The tool holds one of these, so the same tool can be registered against a stub in a test and
/// against the pinned HTTP transport in production.
#[derive(Clone)]
pub struct FetchPolicy {
    /// The transport that performs the request.
    pub fetcher: std::sync::Arc<dyn WebFetcher>,
    /// The deployment's bounds (timeout, caps, redirects, user agent).
    pub limits: FetchLimits,
}

impl FetchPolicy {
    /// A policy over `fetcher` and `limits`.
    pub fn new(fetcher: std::sync::Arc<dyn WebFetcher>, limits: FetchLimits) -> Self {
        FetchPolicy { fetcher, limits }
    }
}

impl std::fmt::Debug for FetchPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchPolicy").field("limits", &self.limits).finish_non_exhaustive()
    }
}
