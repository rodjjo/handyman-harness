//! The **embedded frontend** and the static responses it is served with.
//!
//! The built front end (`frontend/build`) is compiled into the server binary, so a deployment is
//! self-contained and works offline. This module owns the lookup, the MIME type, the SPA fallback and
//! the traversal refusal; the router in `lib.rs` binds it to `/` and to the fallback route.
//!
//! `not_found` deliberately stays in the crate root: the file and text handlers use the same response,
//! so it is a shared HTTP response rather than a static-serving detail.

use axum::{
    body::Body,
    http::{header, Response, StatusCode, Uri},
};
use include_dir::{include_dir, Dir};

use crate::not_found;

/// The compiled frontend embedded at compile time.
///
/// This must exist when the crate compiles — build the frontend
/// (`cd frontend && npm install && npm run build`) before running `cargo build`.
static FRONTEND: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../../frontend/build");

/// Look up a file's contents by its relative path inside the embedded frontend.
fn find(rel: &str) -> Option<Vec<u8>> {
    FRONTEND.get_file(rel).map(|file| file.contents().to_vec())
}

/// Serve a request parsed from a URI using the embedded frontend.
///
/// `pub(crate)` because the router in `lib.rs` binds it to `/` and to the SPA fallback; everything else
/// here is this module's own business.
pub(crate) async fn serve_file(uri: Uri) -> Response<Body> {
    let rel = uri.path().trim_start_matches('/').to_string();
    serve_static(&rel, find)
}

/// Resolve a request to a response given its normalized relative path and a
/// `lookup` closure. Independent of *what* is served, so the server can be
/// tested without the frontend.
fn serve_static(rel: &str, lookup: impl Fn(&str) -> Option<Vec<u8>>) -> Response<Body> {
    let rel = if rel.is_empty() { "index.html" } else { rel };

    if rel.contains("..") {
        return not_found();
    }

    if let Some(body) = lookup(rel) {
        let mime = mime_guess::from_path(rel).first_or_octet_stream();
        return ok_response(&format!("{mime}"), body);
    }

    // SPA fallback: serve index.html for extensionless routes.
    if !rel.contains('.') {
        if let Some(index) = lookup("index.html") {
            return ok_response("text/html; charset=utf-8", index);
        }
    }

    not_found()
}

/// Wrap a byte payload in a `200 OK` response with the given content type.
fn ok_response(content_type: &str, body: Vec<u8>) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .expect("valid response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    async fn body_string(response: Response<Body>) -> String {
        use axum::body::to_bytes;
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    // --- static serving (unchanged behaviour) ------------------------------
    fn sample_filesystem() -> std::collections::HashMap<&'static str, &'static [u8]> {
        let mut fs = HashMap::new();
        fs.insert("index.html", b"<html><head><title>root</title></head><body id=\"root\"></body></html>".as_slice());
        fs.insert("assets/app.js", b"console.log('hi');".as_slice());
        fs.insert("assets/style.css", b"body{color:red}".as_slice());
        fs
    }

    fn lookup_from<'a>(fs: &'a HashMap<&'static str, &'static [u8]>) -> impl Fn(&str) -> Option<Vec<u8>> + 'a {
        move |rel: &str| fs.get(rel).map(|c| c.to_vec())
    }

    #[tokio::test]
    async fn serve_index_html() {
        let fs = sample_filesystem();
        let response = serve_static("index.html", lookup_from(&fs));
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body_string(response).await.contains("root"));
    }

    #[tokio::test]
    async fn empty_path_serves_index() {
        let fs = sample_filesystem();
        let response = serve_static("", lookup_from(&fs));
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body_string(response).await.contains("root"));
    }

    #[tokio::test]
    async fn assets_are_served_with_mime_type() {
        let fs = sample_filesystem();
        let response = serve_static("assets/app.js", lookup_from(&fs));
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert!(headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap().contains("javascript"));
    }

    #[tokio::test]
    async fn missing_asset_is_404() {
        let fs = sample_filesystem();
        let response = serve_static("assets/does-not-exist.js", lookup_from(&fs));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn extensionless_route_falls_back_to_index() {
        let fs = sample_filesystem();
        let response = serve_static("some/deep/route", lookup_from(&fs));
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body_string(response).await.contains("root"));
    }

    #[test]
    fn extensionless_route_without_index_is_404() {
        let fs: HashMap<&'static str, &'static [u8]> = HashMap::new();
        let response = serve_static("some/route", lookup_from(&fs));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn path_traversal_is_rejected() {
        let fs = sample_filesystem();
        let response = serve_static("../Cargo.toml", lookup_from(&fs));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
