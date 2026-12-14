//! The audio-transcriber settings and the in-memory forwarding proxy.
//!
//! The harness never stores a recording. `POST /api/transcribe` takes the browser's audio body,
//! forwards it as `multipart/form-data` to the configured whisper.cpp server's `/inference`, and
//! returns that server's text. The settings modal owns the target URL and the feature switch
//! (`transcriber-settings.yml`).

use super::*;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::Json;
use harness_database::{TranscriberSettings, TRANSCRIBER_SETTINGS_FILE};
use reqwest::multipart::{Form, Part};
use std::time::Duration;

/// The largest recording the proxy accepts. A hold-to-record clip is usually well under this.
pub(crate) const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;

/// The body of `POST /api/transcriber-settings`.
#[derive(Debug, Deserialize)]
pub(crate) struct TranscriberSettingsBody {
    enabled: bool,
    url: String,
}

/// `GET /api/transcriber-settings` — the feature switch and the whisper.cpp server URL.
pub(crate) async fn api_get_transcriber_settings(
    State(hub): State<SessionHub>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let settings = hub
        .database()
        .load_transcriber_settings()
        .map_err(|err| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("could not read transcriber-settings.yml: {err}")))?;
    Ok(Json(settings_body(&settings)))
}

/// `POST /api/transcriber-settings` — enable/disable the control and set the transcriber URL.
pub(crate) async fn api_save_transcriber_settings(
    State(hub): State<SessionHub>,
    Json(body): Json<TranscriberSettingsBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let url = normalize_url(&body.url)?;
    let settings = TranscriberSettings { enabled: body.enabled, url };
    hub.database()
        .save_transcriber_settings(&settings)
        .map_err(|err| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("could not save transcriber-settings.yml: {err}")))?;
    Ok(Json(settings_body(&settings)))
}

/// `POST /api/transcribe` — forward one held recording to the whisper server and return its text.
///
/// The audio exists only in this request's body and the upstream multipart request. Nothing is
/// written to the database, the workspace or a temporary file.
pub(crate) async fn api_transcribe(
    State(hub): State<SessionHub>,
    headers: HeaderMap,
    audio: Bytes,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let settings = hub
        .database()
        .load_transcriber_settings()
        .map_err(|err| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("could not read transcriber-settings.yml: {err}")))?;
    if !settings.enabled {
        return Err(api_error(StatusCode::CONFLICT, "audio transcription is disabled"));
    }
    if audio.is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "the recording is empty"));
    }
    if audio.len() > MAX_AUDIO_BYTES {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the recording is larger than the {MAX_AUDIO_BYTES}-byte limit"),
        ));
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !content_type.starts_with("audio/") && content_type != "application/octet-stream" {
        return Err(api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "the recording must be an audio body (for example audio/webm)",
        ));
    }

    let endpoint = inference_url(&settings.url)?;
    let filename = format!("recording.{}", audio_extension(&content_type));
    let part = Part::bytes(audio.to_vec())
        .file_name(filename)
        .mime_str(&content_type)
        .map_err(|err| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("could not build the audio upload: {err}")))?;
    let form = Form::new()
        .part("file", part)
        .text("response_format", "json")
        .text("temperature", "0.0")
        .text("temperature_inc", "0.2")
        .text("no_speech_thold", "0.6");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|err| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("could not build the transcriber client: {err}")))?;
    let response = client
        .post(endpoint)
        .multipart(form)
        .send()
        .await
        .map_err(|err| api_error(StatusCode::BAD_GATEWAY, format!("could not reach the transcriber: {err}")))?;
    let status = response.status();
    let raw = response
        .text()
        .await
        .map_err(|err| api_error(StatusCode::BAD_GATEWAY, format!("could not read the transcriber's answer: {err}")))?;
    if !status.is_success() {
        return Err(api_error(
            StatusCode::BAD_GATEWAY,
            format!("the transcriber returned {status}: {}", summarize(&raw)),
        ));
    }
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|_| api_error(StatusCode::BAD_GATEWAY, format!("the transcriber did not return JSON: {}", summarize(&raw))))?;
    if let Some(error) = value.get("error").and_then(|value| value.as_str()) {
        return Err(api_error(StatusCode::BAD_GATEWAY, error.to_string()));
    }
    let text = value.get("text").and_then(|value| value.as_str()).unwrap_or("").trim().to_string();
    Ok(Json(serde_json::json!({ "status": "ok", "text": text })))
}

/// The JSON both settings endpoints answer with.
fn settings_body(settings: &TranscriberSettings) -> serde_json::Value {
    serde_json::json!({
        "status": "ok",
        "enabled": settings.enabled,
        "url": settings.url,
        "file": TRANSCRIBER_SETTINGS_FILE,
    })
}

/// Validate and normalize the configured base URL: http(s), a host, no credentials/query/fragment.
fn normalize_url(raw: &str) -> Result<String, (StatusCode, Json<serde_json::Value>)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "a transcriber URL is required"));
    }
    let mut url = reqwest::Url::parse(raw)
        .map_err(|err| api_error(StatusCode::BAD_REQUEST, format!("the transcriber URL is not valid: {err}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(api_error(StatusCode::BAD_REQUEST, "the transcriber URL must use http or https"));
    }
    if url.host_str().is_none() {
        return Err(api_error(StatusCode::BAD_REQUEST, "the transcriber URL needs a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(api_error(StatusCode::BAD_REQUEST, "the transcriber URL must not contain credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(api_error(StatusCode::BAD_REQUEST, "the transcriber URL must not contain a query or fragment"));
    }
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(if path.is_empty() { "/" } else { &path });
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The whisper.cpp inference URL for a configured base (`<base>/inference`).
fn inference_url(base: &str) -> Result<reqwest::Url, (StatusCode, Json<serde_json::Value>)> {
    let mut url = reqwest::Url::parse(base)
        .map_err(|err| api_error(StatusCode::BAD_REQUEST, format!("the transcriber URL is not valid: {err}")))?;
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/inference") {
        let next = if path.is_empty() { "/inference".to_string() } else { format!("{path}/inference") };
        url.set_path(&next);
    }
    Ok(url)
}

/// A filename extension the whisper server's ffmpeg conversion can recognize.
fn audio_extension(content_type: &str) -> &'static str {
    match content_type {
        "audio/webm" => "webm",
        "audio/ogg" => "ogg",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => "m4a",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/flac" => "flac",
        _ => "audio",
    }
}

fn summarize(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= 300 {
        return trimmed.to_string();
    }
    format!("{}…", trimmed.chars().take(300).collect::<String>())
}
