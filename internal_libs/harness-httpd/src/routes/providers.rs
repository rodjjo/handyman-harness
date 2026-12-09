//! Providers, models, the system prompt and the path restrictions.
//!
//! Child of `routes`; the shared fixtures and helpers live in the root.

use super::*;

/// The body of `POST /api/providers`: one provider declaration.
///
/// `id` and `base_url` are required. `api_key` is an optional `${ENV_VAR}` **reference** — a
/// literal secret is refused (see [`validate_api_key`]), because the file is an ordinary settings
/// file and the harness's contract is that a key lives in the environment.
#[derive(Debug, Deserialize)]
pub(crate) struct ProviderBody {
    id: String,
    #[serde(default)]
    name: Option<String>,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
}

/// The body of `POST /api/models`: which provider and model, plus whatever the operator knows.
#[derive(Debug, Deserialize)]
pub(crate) struct ModelSettingBody {
    provider: String,
    id: String,
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    vision: Option<bool>,
}

/// Validate an API-key field: empty, or exactly one `${VAR}` reference.
///
/// A literal secret is refused rather than stored, so `models-settings.yml` never holds a key —
/// the same contract `mcp-servers.yml` gives a header. That is also what makes it safe to echo the
/// field back to the browser: what is stored is a *reference*, never a value.
pub(crate) fn validate_api_key(raw: &str) -> Result<Option<String>, String> {
    let key = raw.trim();
    if key.is_empty() {
        return Ok(None);
    }
    let inner = key.strip_prefix("${").and_then(|rest| rest.strip_suffix('}'));
    let named = inner.is_some_and(|name| {
        !name.is_empty()
            && name.chars().next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    });
    if !named {
        return Err("the API key must be a ${ENV_VAR} reference (e.g. ${OPENROUTER_API_KEY}), never a literal secret".to_string());
    }
    Ok(Some(key.to_string()))
}

/// Shape one provider for the browser: its declaration, whether a key is set, and the models it
/// advertises right now.
///
/// The key is returned as the `${VAR}` **reference** it is stored as — never a value — so the
/// settings modal can show what is configured without the secret ever leaving the environment.
pub(crate) fn provider_view(provider: &harness_database::Provider, models: Vec<ProviderModel>) -> serde_json::Value {
    serde_json::json!({
        "id": provider.id,
        "name": provider.name,
        "label": provider.label(),
        "base_url": provider.base_url,
        "api_key": provider.api_key,
        "has_api_key": provider.api_key.as_ref().is_some_and(|key| !key.trim().is_empty()),
        "models": models,
    })
}

/// `GET /api/providers` — every declared provider, each with the models it advertises.
///
/// The provider read is best-effort and TTL-cached per provider (`?refresh=1` forces a fresh read
/// of every registry): an unreachable provider yields an empty model list rather than an error, so
/// the settings UI still works offline. The saved per-model settings ride along, because the
/// picker and the settings form need both halves in one round trip.
pub(crate) async fn api_list_providers(State(hub): State<SessionHub>, uri: Uri) -> Json<serde_json::Value> {
    let settings = hub.load_model_settings();
    let refresh = matches!(query_param(&uri, "refresh").as_deref(), Some("1") | Some("true"));
    let mut providers = Vec::with_capacity(settings.providers.len());
    for provider in &settings.providers {
        let models = hub.provider_models(&provider.id, refresh).await;
        providers.push(provider_view(provider, models));
    }
    Json(serde_json::json!({
        "status": "ok",
        "providers": providers,
        "saved": settings.models,
        "file": harness_database::MODEL_SETTINGS_FILE,
    }))
}

/// `POST /api/providers` — insert or replace one provider declaration.
pub(crate) async fn api_save_provider(
    State(hub): State<SessionHub>,
    Json(body): Json<ProviderBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let bad = |message: &str| (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "status": "error", "error": message })));
    let id = body.id.trim().to_string();
    if id.is_empty() {
        return Err(bad("provider id is required"));
    }
    let base_url = body.base_url.trim().trim_end_matches('/').to_string();
    if base_url.is_empty() {
        return Err(bad("base URL is required"));
    }
    // The provider is an arbitrary OpenAI-compatible endpoint, so the URL is written whole; it
    // must still be one we can dial.
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(bad("the base URL must start with http:// or https://"));
    }
    let api_key = match validate_api_key(body.api_key.as_deref().unwrap_or("")) {
        Ok(key) => key,
        Err(message) => return Err(bad(&message)),
    };
    let provider = harness_database::Provider {
        id,
        name: body.name.unwrap_or_default().trim().to_string(),
        base_url,
        api_key,
    };
    match hub.upsert_provider(provider) {
        Ok(_) => Ok(Json(serde_json::json!({ "status": "ok" }))),
        Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "status": "error", "error": err })))),
    }
}

/// `DELETE /api/providers/{id}` — drop one provider and the model settings that named it.
pub(crate) async fn api_delete_provider(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match hub.remove_provider(&id) {
        Ok(_) => Ok(Json(serde_json::json!({ "status": "ok" }))),
        Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "status": "error", "error": err })))),
    }
}

/// `POST /api/models` — insert or replace one model's settings, on one provider.
pub(crate) async fn api_save_model(
    State(hub): State<SessionHub>,
    Json(body): Json<ModelSettingBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let bad = |message: &str| (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "status": "error", "error": message })));
    let provider = body.provider.trim().to_string();
    if provider.is_empty() {
        return Err(bad("a provider is required"));
    }
    if hub.provider_pool().provider(&provider).is_none() {
        return Err(bad("that provider is not declared"));
    }
    let id = body.id.trim().to_string();
    if id.is_empty() {
        return Err(bad("model id is required"));
    }
    // A non-positive window is not usable (it would disable metering entirely), so it is stored
    // as "unset" rather than persisted as a broken value.
    let setting = harness_database::ModelSetting {
        provider,
        id,
        context_length: body.context_length.filter(|value| *value > 0),
        vision: body.vision,
    };
    match hub.upsert_model_setting(setting) {
        Ok(saved) => Ok(Json(serde_json::json!({ "status": "ok", "saved": saved.models }))),
        Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "status": "error", "error": err })))),
    }
}

/// `DELETE /api/models/{provider}/{id}` — drop one model's saved settings.
pub(crate) async fn api_delete_model(
    State(hub): State<SessionHub>,
    Path((provider, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match hub.remove_model_setting(&provider, &id) {
        Ok(saved) => Ok(Json(serde_json::json!({ "status": "ok", "saved": saved.models }))),
        Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "status": "error", "error": err })))),
    }
}

/// `GET /api/path-restrictions` — the agent's global path policy.
///
/// Returns what the operator configured (`blocked`, `allow_read`, `allow_list_only`) plus
/// what it *means*: the built-in system base, whether outside reads are in allow-list
/// mode, and the effective read roots the sandbox grants. The settings modal renders all
/// of it so the consequence of a block is visible before it is saved.
pub(crate) async fn api_get_path_restrictions(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    Json(path_restrictions_body(&hub))
}

/// `POST /api/path-restrictions` — replace the policy (validated, persisted, published).
///
/// A configuration Landlock cannot enforce (a blocked path nested inside an allowed one)
/// is a `400` with the reason; nothing is written.
pub(crate) async fn api_save_path_restrictions(
    State(hub): State<SessionHub>,
    Json(req): Json<harness_database::PathRestrictions>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match hub.set_path_restrictions(req) {
        Ok(_) => Ok(Json(path_restrictions_body(&hub))),
        Err(err) => Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({ "status": "error", "error": err })))),
    }
}

/// The JSON body both path-restriction endpoints answer with.
pub(crate) fn path_restrictions_body(hub: &SessionHub) -> serde_json::Value {
    let policy = harness_sandbox::policy_snapshot(&hub.path_policy());
    let to_strings = |paths: &[std::path::PathBuf]| paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
    serde_json::json!({
        "status": "ok",
        "blocked": to_strings(&policy.blocked),
        "allow_read": to_strings(&policy.allow_read),
        "allow_list_only": policy.allow_list_only,
        "read_restricted": policy.allow_list_only(),
        "system_read_roots": harness_sandbox::SYSTEM_READ_ROOTS,
        "effective_read_roots": to_strings(&policy.effective_read_roots()),
        // The weaker tier: `ReadDir | Execute` only, which is what keeps a directory that
        // merely contains a blocked path (and `/` itself) listable.
        "effective_list_roots": to_strings(&policy.effective_list_roots()),
    })
}

/// `GET /api/system-prompt` — the system prompt every request carries, plus the default a
/// reset restores, so the settings tab can show both.
pub(crate) async fn api_get_system_prompt(State(hub): State<SessionHub>) -> Json<serde_json::Value> {
    Json(system_prompt_body(&hub))
}

/// `POST /api/system-prompt` — set the agent's system prompt, or reset it to the default.
///
/// Body: `{ "prompt": "…" }` sets it (a blank prompt resets), and `{ "reset": true }`
/// resets explicitly. The change is persisted (`system-prompt.yml`) and applied to the next
/// turn, since the drive loop reads the prompt per turn.
pub(crate) async fn api_save_system_prompt(
    State(hub): State<SessionHub>,
    Json(req): Json<SystemPromptRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let prompt = if req.reset { None } else { req.prompt };
    match hub.set_system_prompt(prompt) {
        Ok(_) => Ok(Json(system_prompt_body(&hub))),
        Err(err) => Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({ "status": "error", "error": err })))),
    }
}

/// The JSON body both system-prompt endpoints answer with.
pub(crate) fn system_prompt_body(hub: &SessionHub) -> serde_json::Value {
    let prompt = hub.system_prompt();
    let default = hub.default_system_prompt();
    serde_json::json!({
        "status": "ok",
        "prompt": prompt,
        "default": default,
        // Whether the prompt in force is the operator's own (the tab's "custom" hint).
        "custom": prompt != default,
        // The hard-coded prompt, even when this deployment boots with a different
        // baseline (`--system-prompt`), so the tab can offer it verbatim.
        "builtin": harness_config::default_system_prompt(),
    })
}

/// `POST /api/system-prompt`'s body: a new prompt, or a request to reset.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct SystemPromptRequest {
    /// The prompt to use. Blank (or missing) means "reset to the default".
    #[serde(default)]
    prompt: Option<String>,
    /// Reset to the default explicitly, whatever `prompt` says.
    #[serde(default)]
    reset: bool,
}
