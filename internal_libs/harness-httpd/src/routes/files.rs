//! The session's project files: the tree, a text read, an image read and the attachment/media routes.
//!
//! Child of `routes`; the router and the shared helpers live in the crate root.

use super::*;

/// `GET /api/attachments/{session}/{name}` — serve one stored image attachment.
///
/// The name is resolved through the database, which refuses anything that is not a plain file name
/// (no separators, no parent components, no dotfiles), so this route cannot be walked out of the
/// session's directory. A missing attachment and a refused name are the same `404`: the difference
/// would be a way to probe the filesystem.
pub(crate) async fn api_attachment(State(hub): State<SessionHub>, Path((session, name)): Path<(String, String)>) -> Response<Body> {
    let Some(path) = hub.attachment_path(&session, &name) else {
        return Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).expect("a 404 builds");
    };
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).expect("a 404 builds");
    };
    let content_type = mime_guess::from_path(&path).first_or_octet_stream().to_string();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        // The bytes behind a name are immutable (the name is their digest), so a reload should not
        // refetch them.
        .header(header::CACHE_CONTROL, "private, max-age=31536000, immutable")
        .body(Body::from(bytes))
        .expect("a 200 builds")
}

/// `GET /api/sessions/{id}/file?path=…` — one **media** file from a session's workspace, as bytes.
///
/// It serves what the browser can *play*: a picture (the conversation's `read_image` card and the
/// Files tab both draw from here), a sound, or a film — with the content type its container asks
/// for, so `<img>`, `<audio>` and `<video>` all work off the same URL. The path is resolved exactly
/// as the filesystem tools resolve theirs: the session's workspace root, through the operator's live
/// path policy, so this grants the browser nothing the agent did not already have (a denied path is
/// a `404`, like a missing one).
///
/// A browser's media players **seek** with `Range`, so a single range is honoured (`206` with
/// `Content-Range`), and the body is streamed from disk a chunk at a time either way — a film is
/// hundreds of megabytes and must never be read into memory to be served. SVG is served as a
/// picture, and — because an SVG can carry script — under a CSP `sandbox`, so opening one directly
/// cannot reach this origin.
///
/// `404` for an unknown session, a missing file, or a denied path; `415` for a file that is not
/// media at all; `416` for a range past the end.
pub(crate) async fn api_session_file(
    State(hub): State<SessionHub>,
    Path(id): Path<String>,
    uri: Uri,
    headers: axum::http::HeaderMap,
) -> Response<Body> {
    let not_found = || {
        Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).expect("a 404 builds")
    };
    // An unknown session, or one whose workspace has no directory: nothing to resolve against.
    let Some(root) = hub.workspace_root(&id) else {
        return not_found();
    };
    let Some(path) = query_param(&uri, "path").filter(|path| !path.trim().is_empty()) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from("missing 'path'"))
            .expect("a 400 builds");
    };
    let base = std::path::PathBuf::from(&root);
    // The same call the filesystem tools make: the workspace root is the base, both paths are
    // resolved through symlinks, and the policy decides. A denied path reads as a missing one.
    let target = base.join(&path);
    let allowed = harness_sandbox::policy_snapshot(&hub.path_policy())
        .check_path(&base, &target, harness_sandbox::PathAccess::Read)
        .is_ok();
    if !allowed {
        return not_found();
    }
    // Classifying reads only the file's head, so this is cheap even for a film. A path the policy
    // allows but that is not there is a `404`; one that is there and is not media is a `415`.
    let (media, total) = match project::media_of_file(&target) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return Response::builder()
                .status(StatusCode::UNSUPPORTED_MEDIA_TYPE)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(Body::from("not an image, audio or video file"))
                .expect("a 415 builds");
        }
        Err(_) => return not_found(),
    };
    // A single range is what a media player asks for; anything else (or a header we cannot read)
    // is answered whole, which is always a legal response to a range request.
    let requested = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_byte_range(value, total));
    let (status, start, length) = match requested {
        Some(Ok((start, end))) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        Some(Err(())) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .expect("a 416 builds");
        }
        None => (StatusCode::OK, 0, total),
    };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, media.content_type)
        // The file can change under the URL (the agent may rewrite it), so the browser must
        // revalidate rather than reuse a year-old copy the way an immutable attachment can.
        .header(header::CACHE_CONTROL, "private, no-cache")
        // The bytes are shapes, sound and film the *agent* produced: never let a browser
        // second-guess the declared type.
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length.to_string());
    if status == StatusCode::PARTIAL_CONTENT {
        response = response.header(header::CONTENT_RANGE, format!("bytes {start}-{}/{total}", start + length - 1));
    }
    if media.content_type == "image/svg+xml" {
        // An SVG is a *document* that may carry script: sandboxed, opening it directly cannot reach
        // this origin (it still renders fine inside an `<img>`).
        response = response.header(header::CONTENT_SECURITY_POLICY, "sandbox");
    }
    response
        .body(Body::from_stream(file_stream(target, start, length)))
        .expect("a media response builds")
}

/// Parse one `Range: bytes=…` header against a file of `total` bytes.
///
/// Returns the inclusive `(start, end)` a single satisfiable range asks for, `Err(())` when it is
/// unsatisfiable (a `416` — the caller must say how long the file is), and `None` when the header is
/// not a single byte range at all (a multi-range or malformed request is answered with the whole
/// file, which is always allowed). `bytes=-N` means "the last N bytes", `bytes=N-` means "from N on".
pub(crate) fn parse_byte_range(value: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = value.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    if total == 0 {
        return Some(Err(()));
    }
    let (start, end) = match (start.trim(), end.trim()) {
        ("", suffix) => {
            let suffix: u64 = suffix.parse().ok()?;
            if suffix == 0 {
                return Some(Err(()));
            }
            (total.saturating_sub(suffix), total - 1)
        }
        (start, "") => (start.parse().ok()?, total - 1),
        (start, end) => (start.parse().ok()?, end.parse().ok()?),
    };
    if start > end || start >= total {
        return Some(Err(()));
    }
    Some(Ok((start, end.min(total - 1))))
}

/// Stream `length` bytes of `path` from `start`, a chunk at a time.
///
/// The file is opened once and kept in the stream's state, so a film streams from disk without ever
/// being held in memory; a seek happens only for a range.
pub(crate) fn file_stream(
    path: std::path::PathBuf,
    start: u64,
    length: u64,
) -> impl futures::Stream<Item = Result<axum::body::Bytes, std::io::Error>> {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    /// How much is read per poll: big enough to keep a player fed, small enough to stay out of the
    /// way of other sessions.
    const CHUNK: usize = 64 * 1024;
    futures::stream::unfold(
        (path, start, length, None::<tokio::fs::File>),
        |(path, offset, remaining, handle)| async move {
            if remaining == 0 {
                return None;
            }
            let mut file = match handle {
                Some(file) => file,
                None => match tokio::fs::File::open(&path).await {
                    Ok(mut file) => {
                        if offset > 0 && file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
                            return Some((Err(std::io::Error::other("could not seek the media file")), (path, offset, 0, None)));
                        }
                        file
                    }
                    // An error ends the stream (the next poll sees nothing left to read).
                    Err(err) => return Some((Err(err), (path, offset, 0, None))),
                },
            };
            let want = CHUNK.min(remaining.min(usize::MAX as u64) as usize);
            let mut buffer = vec![0u8; want];
            match file.read(&mut buffer).await {
                Ok(0) => None,
                Ok(read) => {
                    buffer.truncate(read);
                    Some((Ok(axum::body::Bytes::from(buffer)), (path, offset, remaining - read as u64, Some(file))))
                }
                Err(err) => Some((Err(err), (path, offset, 0, None))),
            }
        },
    )
}

/// `GET /api/sessions/{id}/tree?path=…` — one directory of a session's workspace.
///
/// The right panel's Files tab walks the project with this: `path` is relative to the workspace root
/// (empty means the root itself), and the answer is `{ path, entries }` — the visible subdirectories
/// first, then the visible files, each alphabetically, with the workspace-relative path the tab asks
/// for them by. An unknown session, a path that leaves the workspace, or a directory that is not
/// there answers in band (`{status:"error", error}`), which is what the tab shows.
pub(crate) async fn api_session_tree(State(hub): State<SessionHub>, Path(id): Path<String>, uri: Uri) -> Json<serde_json::Value> {
    let Some(root) = hub.workspace_root(&id) else {
        return Json(serde_json::json!({ "status": "error", "error": format!("unknown session '{id}'") }));
    };
    let path = query_param(&uri, "path").unwrap_or_default();
    match project::list(std::path::Path::new(&root), &path) {
        Ok((path, entries)) => Json(serde_json::json!({ "status": "ok", "path": path, "entries": entries })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err.message() })),
    }
}

/// `GET /api/sessions/{id}/text?path=…` — one file of a session's workspace, classified.
///
/// Text comes back with its content (`truncated` when it was longer than the viewer's cap), an
/// image with the format it is (`GET /api/sessions/{id}/file` serves the bytes for the `<img>`), and
/// anything else with `binary` — so the tab never has to guess what it is holding. Nothing here
/// writes, and the path is confined to the workspace root like the tree's.
pub(crate) async fn api_session_text(State(hub): State<SessionHub>, Path(id): Path<String>, uri: Uri) -> Json<serde_json::Value> {
    let Some(root) = hub.workspace_root(&id) else {
        return Json(serde_json::json!({ "status": "error", "error": format!("unknown session '{id}'") }));
    };
    let path = query_param(&uri, "path").unwrap_or_default();
    match project::read(std::path::Path::new(&root), &path) {
        Ok(project::FileView::Text { content, truncated, bytes }) => Json(serde_json::json!({
            "status": "ok",
            "kind": "text",
            "path": path,
            "content": content,
            "truncated": truncated,
            "bytes": bytes,
        })),
        Ok(project::FileView::Media { kind, format, content_type, bytes }) => Json(serde_json::json!({
            "status": "ok",
            "kind": kind,
            "path": path,
            "format": format,
            "media": content_type,
            "bytes": bytes,
        })),
        Ok(project::FileView::Binary { bytes }) => Json(serde_json::json!({
            "status": "ok",
            "kind": "binary",
            "path": path,
            "bytes": bytes,
        })),
        Err(err) => Json(serde_json::json!({ "status": "error", "error": err.message() })),
    }
}
