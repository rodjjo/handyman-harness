//! Posting chat turns and attachments through the API.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

/// A base64 `data:` URL for `bytes`.
fn data_url(media_type: &str, bytes: &[u8]) -> String {
    use base64::Engine;
    format!("data:{media_type};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// The scheduling API end to end: a message is queued or steered by `mode`, edited and removed
/// while it is still pending, and moved onto the running turn by the steer endpoint.
#[tokio::test]
async fn the_chat_mode_and_inbox_endpoints_schedule_pending_messages() {
    use harness_surface::InboxTarget;
    let hub = hub_with_db("inbox-api");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    let mut notifications = hub.take_notifications();
    let mut rx = session_turns(&mut notifications, &s.id);
    let bridge = hub.get_bridge(&s.id).unwrap();

    // The default is the queue: the message waits for its own turn.
    let response = post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "queued one" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "accepted", "{body}");
    let queued_id = body["item_id"].as_str().expect("an item id").to_string();
    assert_eq!(rx.try_recv().expect("a wake"), TurnRequest::Inbox);
    assert!(matches!(bridge.inbox().locate(&queued_id), Some((InboxTarget::NextTurn, _))));

    // `mode: "steer"` admits it at the running turn's next step instead.
    let response = post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "steer me", "mode": "steer" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "accepted", "{body}");
    let steer_id = body["item_id"].as_str().expect("an item id").to_string();
    assert!(matches!(bridge.inbox().locate(&steer_id), Some((InboxTarget::NextStep, _))));

    // A mode that is neither is refused rather than silently treated as a queue.
    let response = post_json(&hub, "/api/chat", serde_json::json!({ "session_id": s.id, "message": "x", "mode": "now" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "error", "{body}");

    // Editing keeps the identity and the images, and only works while pending.
    let response = send_json(&hub, axum::http::Method::PATCH, &format!("/api/sessions/{}/inbox/{queued_id}", s.id), serde_json::json!({ "text": "edited" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(bridge.inbox().next_turn[0].text, "edited");
    let response = send_json(&hub, axum::http::Method::PATCH, &format!("/api/sessions/{}/inbox/missing", s.id), serde_json::json!({ "text": "x" })).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "error", "an id that is not pending cannot be edited");

    // Steering a queued message moves it to the running turn — it becomes a second steer.
    let response = post_json(&hub, &format!("/api/sessions/{}/inbox/{queued_id}/steer", s.id), serde_json::json!({})).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    let inbox = bridge.inbox();
    assert!(inbox.next_turn.is_empty(), "the moved message left the queue");
    assert_eq!(inbox.next_step.len(), 2);
    assert_eq!(rx.try_recv().expect("the steer wakes the session"), TurnRequest::Inbox);

    // Removing is durable and idempotent-in-effect: a second delete reports it is gone.
    let response = send_json(&hub, axum::http::Method::DELETE, &format!("/api/sessions/{}/inbox/{steer_id}", s.id), serde_json::json!({})).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(bridge.inbox().next_step.len(), 1);
    let response = send_json(&hub, axum::http::Method::DELETE, &format!("/api/sessions/{}/inbox/{steer_id}", s.id), serde_json::json!({})).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "error", "{body}");

    // The snapshot carries the pending inbox in delivery order, so a reload renders it.
    let snapshot = hub.snapshot(&s.id).unwrap();
    assert_eq!(snapshot.inbox.len(), 1);
    assert_eq!(snapshot.inbox[0].placement, "steering");
    assert_eq!(snapshot.inbox[0].text, "edited");
}

/// A PNG of `width`×`height`, for the upload tests.
#[tokio::test]
async fn a_chat_message_can_carry_a_prepared_image() {
    // The whole upload path, end to end through the real router: the payload is decoded, the
    // image is bounded to 1 166 400 pixels (2100×1050 → 1527×763), stored under the session, carried
    // into the turn as an attachment reference, and served back to the browser by name.
    let hub = hub_with_db("vision-upload");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    // Take the turn receiver so the enqueued request can be inspected (nothing is driving this
    // session in the test).
    let mut notifications = hub.take_notifications();
    let mut rx = session_turns(&mut notifications, &s.id);

    let oversized = test_png(2100, 1050);
    let response = post_json(
        &hub,
        "/api/chat",
        serde_json::json!({
            "session_id": s.id,
            "message": "what is in this picture?",
            "images": [{ "data": data_url("image/png", &oversized), "media_type": "image/png" }],
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "accepted", "{body}");

    // The turn the orchestrator receives carries the image, and the transcript reference is
    // what the browser needs (name) *and* what the request builder needs (path).
    assert_eq!(rx.try_recv().expect("the wake was enqueued"), TurnRequest::Inbox);
    // The message — and its prepared attachment reference — is what the inbox holds; the drive
    // loop appends it to the transcript when it claims it.
    let inbox = hub.get_bridge(&s.id).unwrap().inbox();
    assert_eq!(inbox.next_turn.len(), 1);
    assert_eq!(inbox.next_turn[0].text, "what is in this picture?");
    let images = &inbox.next_turn[0].images;
    assert_eq!(images.len(), 1);
    let image = &images[0];
    // The bound is the pixel budget: √(1 166 400 / 2 205 000) ≈ 0.727, floored per side.
    assert_eq!((image.width, image.height), (1527, 763), "bounded to the 1080×1080 pixel budget");
    assert!(image.width as u64 * image.height as u64 <= harness_images::DEFAULT_MAX_PIXELS);
    assert_eq!(image.media_type, "image/png");
    assert!(image.name.ends_with(".png"), "{image:?}");
    assert!(std::path::Path::new(&image.path).is_file(), "the bytes are stored on disk");
    assert_eq!(image.bytes, std::fs::metadata(&image.path).unwrap().len());

    // …and the browser can fetch exactly those bytes back, by the name the row carries.
    let served = get_uri(&hub, &format!("/api/attachments/{}/{}", s.id, image.name)).await;
    assert_eq!(served.status(), StatusCode::OK);
    assert_eq!(served.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(served.headers()[header::CACHE_CONTROL], "private, max-age=31536000, immutable");
    let bytes = axum::body::to_bytes(served.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes.len() as u64, image.bytes);
    assert_eq!(harness_images::detect_format(&bytes), Some(harness_images::ImageFormat::Png));

    // An unknown attachment is a 404, and so is a name that tries to walk out of the session's
    // directory: the two are indistinguishable on purpose.
    assert_eq!(get_uri(&hub, &format!("/api/attachments/{}/nope.png", s.id)).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get_uri(&hub, &format!("/api/attachments/{}/..%2F..%2Fetc%2Fpasswd", s.id)).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get_uri(&hub, &format!("/api/attachments/other-session/{}", image.name)).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_upload_that_cannot_be_used_is_refused_with_a_reason() {
    let hub = hub_with_db("vision-upload-refused");
    let ws = hub.create_workspace("proj", "/proj").unwrap();
    let s = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &s.id);
    // One receiver, taken once: the refusal cases are checked against it at the end.
    let mut notifications = hub.take_notifications();
    let mut rx = session_turns(&mut notifications, &s.id);

    let chat = |images: serde_json::Value| {
        serde_json::json!({ "session_id": s.id, "message": "hello", "images": images })
    };
    // Too many images for one message.
    let too_many: Vec<serde_json::Value> = (0..super::MAX_IMAGES_PER_MESSAGE + 1)
        .map(|_| serde_json::json!({ "data": data_url("image/png", &test_png(8, 8)) }))
        .collect();
    let response = post_json(&hub, "/api/chat", chat(serde_json::json!(too_many))).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "error");
    assert!(body["error"].as_str().unwrap().contains("at most"), "{body}");

    // A payload that is not base64 at all.
    let response = post_json(&hub, "/api/chat", chat(serde_json::json!([{ "data": "not base64!!" }]))).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "error");
    assert!(body["error"].as_str().unwrap().contains("base64"), "{body}");

    // Base64 that decodes to something that is not an image.
    let response = post_json(&hub, "/api/chat", chat(serde_json::json!([{ "data": data_url("text/plain", b"hello") }]))).await;
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["status"], "error");
    assert!(body["error"].as_str().unwrap().contains("supported image"), "{body}");

    // A refused upload enqueues no turn at all.
    assert!(rx.try_recv().is_err(), "nothing was enqueued");
}
