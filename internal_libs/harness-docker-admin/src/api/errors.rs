//! The `{"message": …}` answers every refusal is written with.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// `{"message": "…"}`, which is what the Docker client prints verbatim — so our sentences reach the
/// person who asked, and never a bare 403.
pub(crate) fn message(status: StatusCode, sentence: &str) -> Response {
    (status, axum::Json(json!({ "message": sentence }))).into_response()
}

pub(crate) fn refusal(sentence: &str) -> Response {
    message(StatusCode::FORBIDDEN, sentence)
}

pub(crate) fn not_found(sentence: &str) -> Response {
    message(StatusCode::NOT_FOUND, sentence)
}

pub(crate) fn bad_request(sentence: &str) -> Response {
    message(StatusCode::BAD_REQUEST, sentence)
}

pub(crate) fn conflict(sentence: &str) -> Response {
    message(StatusCode::CONFLICT, sentence)
}

pub(crate) fn not_implemented(sentence: &str) -> Response {
    message(StatusCode::NOT_IMPLEMENTED, sentence)
}

pub(crate) fn internal(sentence: &str) -> Response {
    harness_log::error("harness-docker-admin", sentence.to_string());
    message(StatusCode::INTERNAL_SERVER_ERROR, sentence)
}
