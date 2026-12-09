//! Connection configuration for talking to one OpenAI-compatible provider.
//!
//! [`ClientConfig`] is the data model the harness builds from an operator's **provider** record
//! (`models-settings.yml`, via `harness-database`): the URL of the provider's OpenAI-compatible
//! API and, when the endpoint wants one, the API key. [`ClientConfig::completions_url`] and
//! [`ClientConfig::models_url`] are the two endpoints the harness uses — chat and the model
//! registry.
//!
//! The base URL is written the whole way (including the `/v1`-style prefix), because a provider is
//! an arbitrary OpenAI-compatible endpoint: there is no single host/port/prefix shape to reconstruct
//! it from, and a proxy may mount the API anywhere.
//!
//! The key is normally a `${ENV_VAR}` reference rather than a literal, expanded from the harness's
//! own environment when a request is built ([`crate::client::OpenAiClient`]) — the same contract
//! `mcp-servers.yml` gives a header. The file read/write itself lives in `harness-database`,
//! keeping this crate a pure transport layer.

/// Everything needed to reach one OpenAI-compatible provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientConfig {
    /// The API root, e.g. `http://127.0.0.1:1234/v1`. The path is kept as written; a trailing
    /// slash is ignored when a request URL is built.
    pub base_url: String,

    /// The API key, or a `${ENV_VAR}` reference to expand when a request is built. `None` (or a
    /// blank value) means the endpoint is unauthenticated — which a local llama.cpp typically is.
    pub api_key: Option<String>,
}

impl ClientConfig {
    /// A config for `base_url` with no key.
    pub fn new(base_url: impl Into<String>) -> Self {
        ClientConfig { base_url: base_url.into(), api_key: None }
    }

    /// The same config with an API key (or a `${ENV_VAR}` reference to one).
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        self.api_key = if key.trim().is_empty() { None } else { Some(key) };
        self
    }

    /// The API root without a trailing slash, so an endpoint can be appended to it.
    pub fn base_url(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    /// The `POST` endpoint for chat completions.
    pub fn completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url())
    }

    /// The `GET` endpoint for the provider's model registry.
    pub fn models_url(&self) -> String {
        format!("{}/models", self.base_url())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_keeps_the_whole_endpoint() {
        let cfg = ClientConfig::new("http://127.0.0.1:1234/v1");
        assert_eq!(cfg.base_url(), "http://127.0.0.1:1234/v1");
        assert_eq!(cfg.completions_url(), "http://127.0.0.1:1234/v1/chat/completions");
        assert_eq!(cfg.models_url(), "http://127.0.0.1:1234/v1/models");
    }

    #[test]
    fn a_trailing_slash_is_ignored_when_an_endpoint_is_appended() {
        let cfg = ClientConfig::new("https://openrouter.ai/api/v1/");
        assert_eq!(cfg.base_url(), "https://openrouter.ai/api/v1");
        assert_eq!(cfg.completions_url(), "https://openrouter.ai/api/v1/chat/completions");
        assert_eq!(cfg.models_url(), "https://openrouter.ai/api/v1/models");
    }

    #[test]
    fn an_api_key_is_optional_and_a_blank_one_is_no_key() {
        assert_eq!(ClientConfig::new("http://x/v1").api_key, None);
        assert_eq!(ClientConfig::new("http://x/v1").with_api_key("  ").api_key, None);
        // The reference is kept exactly as written; it is expanded at request time.
        let keyed = ClientConfig::new("http://x/v1").with_api_key("${OPENROUTER_API_KEY}");
        assert_eq!(keyed.api_key.as_deref(), Some("${OPENROUTER_API_KEY}"));
    }
}
