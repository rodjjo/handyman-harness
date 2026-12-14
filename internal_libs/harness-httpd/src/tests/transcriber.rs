//! Audio transcription: the settings tab's API and the in-memory forwarding proxy.
//!
//! The whisper.cpp server is faked with a local HTTP listener: the test asserts what the harness
//! forwarded (path, multipart file field, filename), that the text comes back, that the switch
//! stops the proxy, and that no recording is written to the database.

use super::*;

use axum::http::Request;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const AUDIO: &[u8] = b"\x1aE\xdf\xa3fake-webm-audio";

/// A tiny HTTP server that records each request and answers like whisper.cpp's `/inference`.
fn fake_whisper(text: &'static str) -> (SocketAddr, Arc<Mutex<Vec<Vec<u8>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake whisper");
    let addr = listener.local_addr().expect("fake whisper addr");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_server = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut raw = Vec::new();
            let mut header_end = None;
            let mut content_length = 0usize;
            let mut buf = [0u8; 8192];
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        content_length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok()).flatten()
                            })
                            .unwrap_or(0);
                    }
                }
                if let Some(pos) = header_end {
                    if raw.len() >= pos + content_length {
                        break;
                    }
                }
            }
            seen_server.lock().expect("seen requests").push(raw);
            let body = format!("{{\"text\":\"{text}\"}}");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (addr, seen)
}

async fn get(hub: &SessionHub, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = router(hub.clone())
        .oneshot(Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = serde_json::from_str(&body_string(response).await).expect("JSON body");
    (status, body)
}

async fn post_json(hub: &SessionHub, uri: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    let response = router(hub.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = serde_json::from_str(&body_string(response).await).expect("JSON body");
    (status, body)
}

async fn post_audio(hub: &SessionHub, content_type: &str, audio: &[u8]) -> (StatusCode, serde_json::Value) {
    let response = router(hub.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/transcribe")
                .header("content-type", content_type)
                .body(Body::from(audio.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = serde_json::from_str(&body_string(response).await).expect("JSON body");
    (status, body)
}

#[tokio::test]
async fn transcriber_settings_forward_audio_without_storing_it_and_can_be_switched_off() {
    let dir = temp_db("transcriber-api");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let (addr, requests) = fake_whisper("hello from whisper");

    // Nothing saved yet: the local whisper.cpp defaults are in force.
    let (status, body) = get(&hub, "/api/transcriber-settings").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert_eq!(body["url"], harness_database::DEFAULT_TRANSCRIBER_URL);

    // Save the fake server as the target (a trailing slash is normalized away).
    let (status, body) = post_json(
        &hub,
        "/api/transcriber-settings",
        serde_json::json!({ "enabled": true, "url": format!("http://{addr}/") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["url"], format!("http://{addr}"));
    assert!(dir.join("transcriber-settings.yml").exists());

    // The recording is forwarded as multipart `file`, and the whisper text comes back.
    let (status, body) = post_audio(&hub, "audio/webm", AUDIO).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["text"], "hello from whisper");

    {
        let requests = requests.lock().expect("seen requests");
        assert_eq!(requests.len(), 1);
        let raw = String::from_utf8_lossy(&requests[0]);
        assert!(raw.starts_with("POST /inference HTTP/1.1\r\n"), "{raw:.300}");
        assert!(raw.to_ascii_lowercase().contains("content-type: multipart/form-data"));
        assert!(raw.contains("name=\"file\""), "the whisper field is `file`");
        assert!(raw.contains("filename=\"recording.webm\""));
        assert!(raw.contains("name=\"response_format\""), "the server is asked for JSON");
        let audio_at = raw.find("fake-webm-audio").expect("the audio bytes reached the transcriber");
        assert!(audio_at > 0);
    }

    // The proxy keeps no copy: the only file in the database is the settings document.
    let entries: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["transcriber-settings.yml".to_string()], "no recording was stored");

    // A URL that already ends at /inference is not doubled.
    let (status, _) = post_json(
        &hub,
        "/api/transcriber-settings",
        serde_json::json!({ "enabled": true, "url": format!("http://{addr}/inference") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_audio(&hub, "audio/webm", AUDIO).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    {
        let requests = requests.lock().expect("seen requests");
        assert_eq!(requests.len(), 2);
        let raw = String::from_utf8_lossy(&requests[1]);
        assert!(raw.starts_with("POST /inference HTTP/1.1\r\n"));
    }

    // Switching it off refuses audio before any upstream request.
    let (status, _) = post_json(
        &hub,
        "/api/transcriber-settings",
        serde_json::json!({ "enabled": false, "url": format!("http://{addr}") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_audio(&hub, "audio/webm", AUDIO).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "audio transcription is disabled");
    assert_eq!(requests.lock().expect("seen requests").len(), 2, "a disabled proxy sends nothing");

    // Only audio reaches the proxy.
    let (status, _) = post_json(
        &hub,
        "/api/transcriber-settings",
        serde_json::json!({ "enabled": true, "url": format!("http://{addr}") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post_audio(&hub, "image/png", AUDIO).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Bad targets are refused rather than saved.
    for url in ["", "ftp://127.0.0.1:1929", "http://user:secret@127.0.0.1:1929", "http://127.0.0.1:1929/?x=1"] {
        let (status, body) = post_json(&hub, "/api/transcriber-settings", serde_json::json!({ "enabled": true, "url": url })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}: {body}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
