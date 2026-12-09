//! `docker logs`: the one-shot and following readers, and the Docker stream framing.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

#[derive(Debug, Deserialize)]
pub(crate) struct LogsQuery {
    tail: Option<String>,
    /// `stdout=0` means "not this stream". Both are captured into one file (a container's output is one
    /// stream to us), so asking for only one gets both — and asking for **neither** gets nothing, which
    /// is what the client asked for.
    #[serde(default)]
    stdout: Option<String>,
    #[serde(default)]
    stderr: Option<String>,
    /// `follow=1` is `docker logs -f`: the answer stays open and carries what the container writes next.
    #[serde(default, deserialize_with = "one_or_many")]
    follow: Vec<String>,
}

pub(crate) async fn logs(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>, Query(query): Query<LogsQuery>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Logs { id: id.clone() }) {
        return response;
    }
    let tail = match query.tail.as_deref() {
        None | Some("all") => None,
        Some(tail) => match tail.parse::<usize>() {
            Ok(tail) => Some(tail),
            Err(_) => return bad_request(&format!("'{tail}' is not a line count")),
        },
    };
    if query.stdout.as_deref() == Some("0") && query.stderr.as_deref() == Some("0") {
        return (StatusCode::OK, [("content-type", "application/vnd.docker.raw-stream")], String::new()).into_response();
    }
    // `docker logs -f` follows the container's log instead of answering once. It is the same reader
    // `attach` uses — the container's own file, framed the way the client reads it — handed to the client
    // as a **streaming body** rather than down an upgraded connection (the `logs` call is an ordinary
    // GET), so a client that asked to follow keeps reading until the container ends.
    let follow = query.follow.iter().any(|value| truthy(value));
    if follow {
        let record = match admin.manager.get(&workspace.reference, &id) {
            Ok(record) => record,
            Err(err) => return not_found(&err),
        };
        let text = fs::read(record.bundle.join("log")).unwrap_or_default();
        let offset = match tail {
            None => 0,
            Some(tail) => tail_offset(&text, tail),
        };
        let state = Follower {
            log: fs::File::open(record.bundle.join("log")).ok(),
            bundle: record.bundle.clone(),
            offset,
            tty: record.tty,
        };
        let stream = futures::stream::unfold(state, |mut state| async move {
            loop {
                let (bytes, next) = log_since(&mut state.log, state.offset);
                state.offset = next;
                let ended = match harness_docker_containers::ContainerRecord::read(&state.bundle) {
                    Ok(current) => !matches!(
                        current.status,
                        harness_docker_containers::Status::Created | harness_docker_containers::Status::Running
                    ),
                    Err(_) => true,
                };
                if !bytes.is_empty() {
                    let framed = if state.tty { bytes } else { frames(1, &bytes) };
                    return Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(framed)), state));
                }
                if ended {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/vnd.docker.raw-stream")
            .body(Body::from_stream(stream))
            .unwrap_or_else(|err| internal(&format!("cannot answer the log follow: {err}")));
    }
    match admin.manager.logs(&workspace.reference, &id, tail) {
        Ok(text) => {
            // What `docker logs` reads. A container **without** a terminal gets the multiplexed framing
            // the client insists on — a stream byte, three zero bytes and a big-endian length — and one
            // that asked for a terminal gets the bytes as they are, which is how the daemon answers too
            // (`docker logs` decides by the container's own `Tty`).
            let tty = admin.manager.get(&workspace.reference, &id).map(|record| record.tty).unwrap_or(false);
            let body = if tty { text.into_bytes() } else { multiplexed(&text) };
            (StatusCode::OK, [("content-type", "application/vnd.docker.raw-stream")], body).into_response()
        }
        Err(err) => not_found(&err),
    }
}

/// What a `logs --follow` stream remembers: the **open** log it is reading (held, so a container that
/// removes itself still has its last words delivered, exactly as the attach path does), the bundle whose
/// record says whether the container is still there, and how far it has read.
pub(crate) struct Follower {
    log: Option<fs::File>,
    bundle: std::path::PathBuf,
    offset: u64,
    tty: bool,
}

/// Where the last `tail` lines of a log begin, in bytes — the offset a `logs --tail N --follow` starts
/// reading from, so the tail is the **end** of what is already there and not the whole file.
pub(crate) fn tail_offset(text: &[u8], tail: usize) -> u64 {
    if tail == 0 {
        return text.len() as u64;
    }
    let mut seen = 0usize;
    let mut start = text.len();
    for (index, byte) in text.iter().enumerate().rev() {
        if *byte == b'\n' && index + 1 < text.len() {
            seen += 1;
            if seen == tail {
                start = index + 1;
                break;
            }
        }
    }
    if seen < tail {
        start = 0;
    }
    start as u64
}

/// One chunk of the Docker log stream: the stream's number, three padding bytes, then the payload's
/// length big-endian, then the payload.
///
/// A client that reads a `vnd.docker.raw-stream` **takes the first byte as the stream number**, so a
/// plain-text body is refused with `unrecognized stream: 104` — the `h` of the container's own output,
/// which is what a real `docker logs` printed before this existed. Our log file is the container's
/// combined output, so every chunk is framed as `stdout` (1): the alternative would be a second file and
/// a promise about interleaving that no reader needs.
pub(crate) fn multiplexed(text: &str) -> Vec<u8> {
    frames(1, text.as_bytes())
}

/// The same framing for a **read** rather than a whole string: what a live `attach` sends as the
/// container writes.
pub(crate) fn frames(stream: u8, payload: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(payload.len() + 8);
    framed.push(stream);
    framed.extend_from_slice(&[0, 0, 0]);
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(payload);
    framed
}

/// What a container's log has gained past `offset`, and where a reader has got to now.
///
/// A block that is not there yet (or a container whose bundle has just been swept) is **no bytes**
/// rather than an error: an attach outlives neither the container nor its log, and the caller's next
/// question is whether the container has ended.
/// The bytes the container has written since `offset`, from a handle the caller **keeps open**.
///
/// The handle is held rather than reopened for a reason that is only visible with `--rm`: a container
/// that asks to be removed deletes its whole bundle the moment it ends, so a reader that reopened
/// `log` would find nothing — measured live, `docker run --rm` printed its container's output as
/// **nothing at all**. An open descriptor keeps the file readable after the unlink, so the last bytes
/// the container wrote are still delivered.
pub(crate) fn log_since(log: &mut Option<fs::File>, offset: u64) -> (Vec<u8>, u64) {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Some(file) = log.as_mut() else { return (Vec::new(), offset) };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return (Vec::new(), offset);
    }
    let mut buffer = Vec::new();
    if file.read_to_end(&mut buffer).is_err() {
        return (Vec::new(), offset);
    }
    let read = buffer.len() as u64;
    (buffer, offset + read)
}
