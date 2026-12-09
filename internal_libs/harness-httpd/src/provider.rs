//! The **provider pool**: every OpenAI-compatible provider this deployment can talk to, and the
//! transport each one needs.
//!
//! A provider is an operator setting (`models-settings.yml`, read through `harness-database`): an
//! id, a display name, an API base URL, and an optional `${ENV_VAR}` key. This module turns that
//! declaration into the two things a turn needs — a client to send to, and the provider's own list
//! of models to pick from — and caches both.
//!
//! It exists because the harness serves **many** providers at once. Sessions on different providers
//! run in parallel (one drive task each), so there is no single client to share: each session's
//! turn resolves *its* provider's client here. What the clients **do** share is the tool registry
//! ([`ProviderPool::new`] takes the one `harness-core` registers into), so a bridged MCP tool or a
//! filesystem tool is available whichever provider a session runs on.
//!
//! Both caches are dropped the moment the declarations change ([`ProviderPool::invalidate`]), so
//! editing a URL or a key in the settings modal takes effect on the next turn — no restart.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_client::OpenAiClient;
use harness_client::tools::ToolRegistry;
use harness_database::{Database, ModelSetting, ModelSettings, Provider};

use crate::ProviderModel;

/// How long a fetched provider model registry is served from cache before a normal request
/// re-fetches it. A registry changes rarely; an explicit `?refresh=1` (the settings modal's
/// Refresh) bypasses this.
pub const PROVIDER_MODELS_TTL: Duration = Duration::from_secs(60);

/// A fetched provider model registry plus when it was collected.
#[derive(Debug, Clone)]
struct CachedModels {
    models: Vec<ProviderModel>,
    fetched: Instant,
}

/// The deployment's providers, their clients, and their model registries.
pub struct ProviderPool {
    db: Database,
    /// The one tool registry every provider's client borrows. `harness-core` registers the
    /// harness's tools into it, so a client built later (a provider added at runtime) starts with
    /// the same toolset already in place.
    registry: Arc<Mutex<ToolRegistry>>,
    /// One client per provider id, built on first use from the declaration in force then.
    clients: Mutex<HashMap<String, Arc<OpenAiClient>>>,
    /// One model registry per provider id, with the TTL cache in front of it.
    models: Mutex<HashMap<String, CachedModels>>,
}

impl ProviderPool {
    /// A pool over `db`, whose clients share `registry`.
    pub fn new(db: Database, registry: Arc<Mutex<ToolRegistry>>) -> Self {
        ProviderPool {
            db,
            registry,
            clients: Mutex::new(HashMap::new()),
            models: Mutex::new(HashMap::new()),
        }
    }

    /// The whole `models-settings.yml` document in force (providers + model settings).
    ///
    /// A read failure is reported as the empty document, so a corrupt file disables the feature
    /// rather than taking the server down; the API surfaces the same emptiness as "no providers".
    pub fn settings(&self) -> ModelSettings {
        self.db.load_model_settings().unwrap_or_default()
    }

    /// The declared providers, in order.
    pub fn providers(&self) -> Vec<Provider> {
        self.settings().providers
    }

    /// The provider with `id`, if it is declared.
    pub fn provider(&self, id: &str) -> Option<Provider> {
        self.settings().provider(id).cloned()
    }

    /// The saved model settings for (`provider`, `model`), if any.
    pub fn model_setting(&self, provider: &str, model: &str) -> Option<ModelSetting> {
        self.settings().get(provider, model).cloned()
    }

    /// The resolved client for `provider`, building and caching it on first use.
    ///
    /// `None` when no provider by that id is declared — which is the "this session has no route"
    /// case a turn must refuse rather than guess at.
    pub fn client_for(&self, provider: &str) -> Option<Arc<OpenAiClient>> {
        if let Ok(clients) = self.clients.lock() {
            if let Some(client) = clients.get(provider) {
                return Some(Arc::clone(client));
            }
        }
        let declared = self.provider(provider)?;
        let client = Arc::new(
            OpenAiClient::new(declared.base_url)
                .with_api_key(declared.api_key)
                .with_shared_registry(Arc::clone(&self.registry)),
        );
        if let Ok(mut clients) = self.clients.lock() {
            // Another task may have built it while this one read the file; keep the first.
            return Some(Arc::clone(clients.entry(provider.to_string()).or_insert(client)));
        }
        Some(client)
    }

    /// Drop everything cached for `provider`, so the next turn rebuilds it from the file.
    pub fn invalidate(&self, provider: &str) {
        if let Ok(mut clients) = self.clients.lock() {
            clients.remove(provider);
        }
        if let Ok(mut models) = self.models.lock() {
            models.remove(provider);
        }
    }

    /// Drop every cached client and registry (a provider was removed, or the list was replaced).
    pub fn invalidate_all(&self) {
        if let Ok(mut clients) = self.clients.lock() {
            clients.clear();
        }
        if let Ok(mut models) = self.models.lock() {
            models.clear();
        }
    }

    /// One provider's model registry, served from the cache while it is fresh.
    ///
    /// A miss (or `refresh`) collects it once from the provider and caches it, so the front end's
    /// repeated `GET /api/providers` calls do not pay a provider round-trip each time. A failed
    /// collection caches the empty list, so the UI stays responsive while a provider is down.
    pub async fn models(&self, provider: &str, refresh: bool) -> Vec<ProviderModel> {
        if !refresh {
            if let Ok(models) = self.models.lock() {
                if let Some(cached) = models.get(provider) {
                    if cached.fetched.elapsed() < PROVIDER_MODELS_TTL {
                        return cached.models.clone();
                    }
                }
            }
        }
        let fetched = self.fetch_models(provider).await;
        if let Ok(mut models) = self.models.lock() {
            models.insert(provider.to_string(), CachedModels { models: fetched.clone(), fetched: Instant::now() });
        }
        fetched
    }

    /// Collect one provider's registry from the provider itself. Empty on any failure.
    async fn fetch_models(&self, provider: &str) -> Vec<ProviderModel> {
        let Some(client) = self.client_for(provider) else { return Vec::new() };
        let Ok(body) = client.fetch_models().await else { return Vec::new() };
        parse_provider_models(&body)
    }

    /// Warm every declared provider's registry in the background, so the first page load after a
    /// restart does not pay the round-trips.
    pub async fn warm(&self) {
        for provider in self.providers() {
            let _ = self.models(&provider.id, true).await;
        }
    }

    /// The context window a provider advertised for one of its models, **from the cache only**.
    ///
    /// Context resolution runs per turn and must never wait on a provider, so this never fetches:
    /// the cache is warmed at startup and by the settings API, and an un-warmed provider simply
    /// advertises nothing — the operator's saved setting, or the built-in default, then applies.
    pub fn cached_window(&self, provider: &str, model: &str) -> Option<u64> {
        let models = self.models.lock().ok()?;
        models.get(provider)?.models.iter().find(|entry| entry.id == model)?.context_length
    }

    /// Seed one provider's cached registry. **Test-only**: production fills the cache by asking
    /// the provider ([`Self::models`]), and a unit test has no provider to ask.
    #[cfg(test)]
    pub fn seed_cached_models(&self, provider: &str, models: Vec<ProviderModel>) {
        if let Ok(mut cache) = self.models.lock() {
            cache.insert(provider.to_string(), CachedModels { models, fetched: Instant::now() });
        }
    }

    /// The model ids a provider advertised, from the cache only (see [`Self::cached_window`]).
    pub fn cached_model_ids(&self, provider: &str) -> Vec<String> {
        self.models
            .lock()
            .ok()
            .and_then(|models| models.get(provider).map(|cached| cached.models.iter().map(|m| m.id.clone()).collect()))
            .unwrap_or_default()
    }
}

/// The context window a provider's model entry advertises, if any.
///
/// Three shapes, in order of specificity: OpenAI's `context_length`, vLLM's `max_model_len`, and
/// llama.cpp's `meta.n_ctx`. The last one matters most in practice: llama.cpp's OpenAI-compatible
/// `/v1/models` entries carry **no** top-level window, so without it the harness falls back to its
/// 128k default while the server is really serving e.g. 100096 — compaction then triggers far too
/// late and the request overflows (`400 ... exceeds the available context size`).
///
/// `meta.n_ctx_train` is deliberately NOT consulted: it is the window the model was *trained* for,
/// larger than the one actually allocated, and trusting it would be worse than the default.
pub(crate) fn provider_model_context_length(model: &serde_json::Value) -> Option<u64> {
    model
        .get("context_length")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| model.get("max_model_len").and_then(serde_json::Value::as_u64))
        .or_else(|| model.get("meta").and_then(|meta| meta.get("n_ctx")).and_then(serde_json::Value::as_u64))
}

/// Read a provider's `/models` body into the picker's shape.
///
/// The OpenAI shape is `{"data": [{"id": …, "context_length"?: …}]}`; an entry without a usable
/// `id` is skipped rather than invented. Any other shape yields nothing — a registry is a
/// convenience, never a dependency.
fn parse_provider_models(body: &serde_json::Value) -> Vec<ProviderModel> {
    body.get("data")
        .and_then(serde_json::Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    let id = model.get("id").and_then(serde_json::Value::as_str)?.to_string();
                    let context_length = provider_model_context_length(model);
                    Some(ProviderModel { id, context_length })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_models_reads_the_openai_shape_and_skips_entrys_without_an_id() {
        let body = serde_json::json!({
            "data": [
                { "id": "a", "context_length": 4096 },
                { "id": "b", "max_model_len": 8192 },
                { "id": "c", "meta": { "n_ctx": 100096 } },
                { "id": "d" },
                { "context_length": 1 },
            ]
        });
        let models = parse_provider_models(&body);
        assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["a", "b", "c", "d"]);
        assert_eq!(models[0].context_length, Some(4096));
        assert_eq!(models[1].context_length, Some(8192));
        assert_eq!(models[2].context_length, Some(100096));
        assert_eq!(models[3].context_length, None);

        // Anything that is not the OpenAI shape yields nothing at all.
        assert!(parse_provider_models(&serde_json::json!({})).is_empty());
        assert!(parse_provider_models(&serde_json::json!({ "data": "nope" })).is_empty());
    }
}
