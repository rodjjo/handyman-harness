//! The BuildKit **gRPC proxy** behind `POST /grpc` (`specs/buildkit-support.md` §4.1/§4.4).
//!
//! A `docker` client that reads `Builder-Version: 2` from `/_ping` derives its BuildKit client from
//! `DialHijack("/grpc", "h2c")`: after the upgrade the client is a **gRPC client** and the daemon is
//! the gRPC server. This deployment's daemon is a separate rootless `buildkitd`, so the connection is
//! forwarded to its unix socket at the HTTP/2 layer — every BuildKit RPC (`ListWorkers`, `Info`,
//! `Solve`, `Status`, `DiskUsage`, `Prune`, …) is answered by upstream BuildKit itself.
//!
//! One request needs translating rather than forwarding. buildx's **docker driver** reports
//! `IsMobyDriver() == true`, so it renames its image exporter to `moby` (`build/opt.go`), expecting the
//! dockerd it thinks it is talking to to load the result into the image store. Upstream `buildkitd` has
//! no `moby` exporter — measured: `failed to solve: exporter "moby" could not be found` — and, because
//! buildx registers no session output for a `moby` export either, the archive the `docker` exporter
//! would stream has nowhere to go. So this proxy rewrites that one exporter to **`image`** (the build
//! lands in the daemon's own content store) and then moves the result into the harness's `ImageStore`
//! through the daemon's **`Content`** service: the manifest, configuration and every layer are read
//! back by digest, framed as the OCI layout the store's archive door already imports, and stored.
//!
//! Nothing else is interpreted: every other field of the solve is copied byte for byte, and the
//! response and its gRPC trailers are passed through untouched.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use harness_docker_images::ImageStore;
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message as _;

/// The BuildKit paths this proxy has an opinion about.
const SOLVE: &str = "/moby.buildkit.v1.Control/Solve";
const READ_CONTENT: &str = "/containerd.services.content.v1.Content/Read";
/// What buildx's docker driver calls the exporter, and what upstream `buildkitd` actually has.
const MOBY_EXPORTER: &str = "moby";
const IMAGE_EXPORTER: &str = "image";

/// Serve one hijacked `/grpc` connection: HTTP/2 from the client, HTTP/2 to the workspace's daemon,
/// with the `moby` exporter translated on the way through.
pub async fn serve<I>(
    client: I,
    daemon_socket: PathBuf,
    store: ImageStore,
    workspaces: Arc<dyn super::Workspaces>,
    workspace: super::WorkspaceView,
) -> Result<(), String>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let daemon = tokio::net::UnixStream::connect(&daemon_socket)
        .await
        .map_err(|err| format!("cannot reach the BuildKit daemon at {}: {err}", daemon_socket.display()))?;
    let (sender, connection) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(daemon))
        .await
        .map_err(|err| format!("cannot speak HTTP/2 to the BuildKit daemon: {err}"))?;
    // The daemon-side connection drives every multiplexed stream; it ends with the client's.
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let state = Arc::new(Proxy { store, daemon_socket, workspaces, workspace });
    let service = service_fn(move |request: Request<Incoming>| {
        let sender = sender.clone();
        let state = Arc::clone(&state);
        async move { Ok::<_, Infallible>(forward(sender, request, state).await) }
    });
    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .serve_connection(client, service)
        .await
        .map_err(|err| format!("the BuildKit connection ended: {err}"))
}

/// What every stream on one `/grpc` connection shares: the harness store, and the daemon socket the
/// `Content` service is read over.
struct Proxy {
    store: ImageStore,
    daemon_socket: PathBuf,
    /// The deployment's workspaces and the one this connection builds for: a build that stores its
    /// image also **allows** it for that workspace, when the workspace may administer images.
    workspaces: Arc<dyn super::Workspaces>,
    workspace: super::WorkspaceView,
}

/// Forward one BuildKit request to the daemon, translating a `moby` solve and storing its result.
async fn forward(
    mut sender: hyper::client::conn::http2::SendRequest<Body>,
    request: Request<Incoming>,
    state: Arc<Proxy>,
) -> Response<Body> {
    let is_solve = request.uri().path() == SOLVE;
    let (parts, body) = request.into_parts();
    // A solve is a single unary gRPC message, so it is read whole, rewritten, and re-framed; every
    // other call — including the `Status` stream that runs beside it — is streamed through as it is.
    // `built` is `Some` only for a `moby` export — the one case whose result has to be moved into the
    // harness store — and the rewrite may also have dropped a host-network entitlement, which changes
    // the request without changing what the answer means.
    let (body, built) = if is_solve {
        let bytes = match axum::body::to_bytes(Body::new(body), 64 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(err) => return trailers_only(13, &format!("the solve request could not be read: {err}")),
        };
        match rewrite_solve(&bytes) {
            Ok(Some((rewritten, tags))) => (Body::from(rewritten), tags),
            Ok(None) => (Body::from(bytes), None),
            Err(err) => return trailers_only(13, &err),
        }
    } else {
        (Body::new(body), None)
    };
    let upstream = Request::from_parts(parts, body);
    let response = match sender.send_request(upstream).await {
        Ok(response) => response,
        Err(err) => return trailers_only(14, &format!("the BuildKit daemon did not answer: {err}")),
    };
    let Some(tags) = built else {
        return response.map(Body::new);
    };
    // A translated solve: read its answer for the image digest, move the image into the harness store,
    // and hand the answer on unchanged (body and trailers both — a gRPC client reads `grpc-status` from
    // the trailers, so dropping them would turn a good build into a protocol error).
    let (parts, body) = response.into_parts();
    let collected = match Body::new(body).collect().await {
        Ok(collected) => collected,
        Err(err) => return trailers_only(13, &format!("the solve answer could not be read: {err}")),
    };
    let trailers = collected.trailers().cloned();
    let body_bytes = collected.to_bytes();
    let status = grpc_status(&parts.headers, trailers.as_ref());
    harness_log::debug(
        "harness-docker-admin",
        format!(
            "BuildKit solve answer: grpc-status {status}, {} body byte(s), trailers {}, header status {:?}",
            body_bytes.len(),
            if trailers.is_some() { "present" } else { "absent" },
            parts.headers.get("grpc-status").and_then(|value| value.to_str().ok()),
        ),
    );
    // A failed solve answers a non-zero `grpc-status` (often with no message at all). Hand that answer
    // straight back: the client must read BuildKit's own error, not a store-side complaint about a
    // digest that was never produced.
    if status != 0 {
        return reframe(parts, body_bytes, trailers);
    }
    if let Err(err) = store_built_image(&state, &tags, &body_bytes).await {
        return trailers_only(13, &err);
    }
    reframe(parts, body_bytes, trailers)
}

/// The gRPC status of a collected answer: the trailers' `grpc-status`, or the headers' on a
/// trailers-only response, and `0` when neither names one — which is a successful unary call.
fn grpc_status(headers: &hyper::HeaderMap, trailers: Option<&hyper::HeaderMap>) -> i32 {
    trailers
        .and_then(|trailers| trailers.get("grpc-status"))
        .or_else(|| headers.get("grpc-status"))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i32>().ok())
        .unwrap_or(0)
}

/// Hand a collected body and its trailers on as a stream, with the `Content-Length` a collector may
/// have set removed — the framing is the stream's, and a stale length would truncate it.
fn reframe(
    mut parts: hyper::http::response::Parts,
    body: axum::body::Bytes,
    trailers: Option<hyper::HeaderMap>,
) -> Response<Body> {
    parts.headers.remove(hyper::header::CONTENT_LENGTH);
    // A **trailers-only** answer (the headers carry `grpc-status`, there is no body and no trailer
    // block) has to go back exactly that way. Measured: a failed `Solve` answers `grpc-status: 2` in
    // the headers and nothing else, and re-emitting an empty DATA frame turns it into a stream that
    // ends without trailers — the client then reads *"server closed the stream without sending
    // trailers"* and BuildKit's own error is lost. `Empty` reports `is_end_stream()`, so hyper puts
    // END_STREAM on the HEADERS frame, which is a trailers-only response.
    if body.is_empty() && trailers.is_none() {
        return Response::from_parts(parts, Body::new(http_body_util::Empty::<axum::body::Bytes>::new()));
    }
    let mut frames: Vec<Result<hyper::body::Frame<axum::body::Bytes>, std::io::Error>> = Vec::with_capacity(2);
    frames.push(Ok(hyper::body::Frame::data(body)));
    if let Some(trailers) = trailers {
        frames.push(Ok(hyper::body::Frame::trailers(trailers)));
    }
    let stream = http_body_util::StreamBody::new(futures::stream::iter(frames));
    Response::from_parts(parts, Body::new(stream))
}

/// Read the built image out of the daemon's content store and put it in the harness store.
///
/// The digest comes from the solve's own `ExporterResponse` (`containerimage.digest`), and every blob
/// is read back through `Content.Read` by digest — the daemon's content-addressed store is the source
/// of truth, so nothing is re-exported or re-compressed. The bytes are framed as the **OCI layout** the
/// store's archive door already reads (`oci-layout`, `index.json`, `blobs/sha256/…`), which carries the
/// tags as the index's `org.opencontainers.image.ref.name`, exactly as a `buildx --output type=oci`
/// archive does.
async fn store_built_image(state: &Proxy, tags: &[String], solve_answer: &[u8]) -> Result<(), String> {
    if solve_answer.len() < 5 {
        return Err("the solve answer is not a gRPC message".to_string());
    }
    let length = u32::from_be_bytes([solve_answer[1], solve_answer[2], solve_answer[3], solve_answer[4]]) as usize;
    let Some(message) = solve_answer.get(5..5 + length) else {
        return Err("the solve answer is shorter than its gRPC frame claims".to_string());
    };
    let answer = SolveResponse::decode(message)
        .map_err(|err| format!("the solve answer is not a BuildKit SolveResponse: {err}"))?;
    let Some(digest) = answer.exporter_response.get("containerimage.digest") else {
        return Err("the build answered no image digest, so there is nothing to store".to_string());
    };
    // The name the image will be allowed by, kept before the manifest walk shadows `digest`.
    let built_digest = digest.clone();
    let channel = super::buildkit_session::connect(&state.daemon_socket).await?;
    let manifest = read_content(&channel, digest).await?;
    let parsed: serde_json::Value = serde_json::from_slice(&manifest)
        .map_err(|err| format!("the built image's manifest is not JSON: {err}"))?;
    // `image` export of a multi-platform solve answers an index; take this host's manifest out of it.
    let (manifest, parsed) = if parsed["mediaType"].as_str() == Some("application/vnd.oci.image.index.v1+json")
        || parsed["manifests"].is_array()
    {
        let (digest, manifest) = host_manifest(&channel, &parsed).await?;
        let parsed = serde_json::from_slice(&manifest)
            .map_err(|err| format!("the built image's manifest is not JSON: {err}"))?;
        (ManifestBlob { digest, bytes: manifest }, parsed)
    } else {
        (ManifestBlob { digest: digest.clone(), bytes: manifest }, parsed)
    };
    let config_digest = parsed["config"]["digest"]
        .as_str()
        .ok_or_else(|| "the built image's manifest names no configuration".to_string())?
        .to_string();
    let mut blobs: Vec<(String, Vec<u8>)> = Vec::new();
    blobs.push((config_digest.clone(), read_content(&channel, &config_digest).await?));
    for layer in parsed["layers"]
        .as_array()
        .ok_or_else(|| "the built image's manifest names no layers".to_string())?
    {
        let digest = layer["digest"]
            .as_str()
            .ok_or_else(|| "a layer in the built image names no digest".to_string())?
            .to_string();
        blobs.push((digest.clone(), read_content(&channel, &digest).await?));
    }
    let archive = oci_archive(&manifest, &blobs, tags)?;
    // The store owns the staging path, and creates `incoming/` on the way: a build whose base image came
    // from the network (the default, `--buildkit-pull-through`) never touched the harness store, so on a
    // deployment that has never pulled or loaded anything the directory is not there yet.
    let destination = state
        .store
        .incoming_file(&format!("buildkit-{}.tar", uuid::Uuid::new_v4()))?;
    let store = state.store.clone();
    let destination_for_task = destination.clone();
    let imported = tokio::task::spawn_blocking(move || {
        std::fs::write(&destination_for_task, &archive)
            .map_err(|err| format!("the built image archive '{}' cannot be written: {err}", destination_for_task.display()))?;
        let outcome = harness_docker_images::archive::import_archive(&store, &archive[..]);
        let _ = std::fs::remove_file(&destination_for_task);
        outcome.map(|_| ()).map_err(|err| format!("the built image could not be stored: {err}"))
    })
    .await
    .map_err(|err| format!("the built image could not be stored: {err}"))?;
    imported?;
    // **After** the import, never before: the workspace that built the image may run it — it is an
    // image administrator, the `Action::Build` the hijack was judged with — named by the tag the client
    // asked for, or by the digest when it named none. A build whose import failed allowed nothing.
    let rule = tags.first().cloned().unwrap_or(built_digest);
    let note = super::allow_the_image_it_created(state.workspaces.as_ref(), &state.workspace, &rule);
    harness_log::info("harness-docker-admin", format!("the built image: {note}"));
    Ok(())
}

/// The manifest a multi-platform answer names for this host.
async fn host_manifest(
    channel: &tonic::transport::Channel,
    index: &serde_json::Value,
) -> Result<(String, Vec<u8>), String> {
    let host = harness_docker_images::Platform::host();
    let manifests = index["manifests"].as_array().cloned().unwrap_or_default();
    let chosen = manifests
        .iter()
        .find(|manifest| {
            let platform = &manifest["platform"];
            platform["os"].as_str() == Some(host.os.as_str()) && platform["architecture"].as_str() == Some(host.architecture.as_str())
        })
        .or_else(|| manifests.first())
        .ok_or_else(|| "the built image's index names no manifest".to_string())?;
    let digest = chosen["digest"]
        .as_str()
        .ok_or_else(|| "a manifest in the built image's index names no digest".to_string())?
        .to_string();
    let bytes = read_content(channel, &digest).await?;
    Ok((digest, bytes))
}

/// One manifest, with the digest its blobs are named by.
struct ManifestBlob {
    digest: String,
    bytes: Vec<u8>,
}

/// Frame the manifest, configuration and layers as the OCI layout the store's archive door imports.
fn oci_archive(manifest: &ManifestBlob, blobs: &[(String, Vec<u8>)], tags: &[String]) -> Result<Vec<u8>, String> {
    let media_type = serde_json::from_slice::<serde_json::Value>(&manifest.bytes)
        .ok()
        .and_then(|parsed| parsed["mediaType"].as_str().map(str::to_string))
        .unwrap_or_else(|| "application/vnd.oci.image.manifest.v1+json".to_string());
    let mut descriptor = serde_json::json!({
        "mediaType": media_type,
        "digest": manifest.digest,
        "size": manifest.bytes.len(),
    });
    if let Some(tag) = tags.first() {
        descriptor["annotations"] = serde_json::json!({ "org.opencontainers.image.ref.name": tag });
    }
    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [descriptor],
    });

    let mut builder = tar::Builder::new(Vec::new());
    append(&mut builder, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    append(
        &mut builder,
        "index.json",
        &serde_json::to_vec(&index).map_err(|err| format!("cannot write the image index: {err}"))?,
    )?;
    append(&mut builder, &blob_name(&manifest.digest), &manifest.bytes)?;
    for (digest, bytes) in blobs {
        append(&mut builder, &blob_name(digest), bytes)?;
    }
    builder.into_inner().map_err(|err| format!("cannot finish the image archive: {err}"))
}

fn blob_name(digest: &str) -> String {
    format!("blobs/sha256/{}", digest.trim_start_matches("sha256:"))
}

fn append(builder: &mut tar::Builder<Vec<u8>>, name: &str, bytes: &[u8]) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append_data(&mut header, name, bytes)
        .map_err(|err| format!("cannot write '{name}' into the image archive: {err}"))
}

/// `Content.Read` — one blob out of the daemon's content-addressed store, by digest.
async fn read_content(channel: &tonic::transport::Channel, digest: &str) -> Result<Vec<u8>, String> {
    let mut grpc = tonic::client::Grpc::new(channel.clone());
    grpc.ready()
        .await
        .map_err(|err| format!("the BuildKit content service is not ready: {err}"))?;
    let request = ReadContentRequest {
        digest: digest.to_string(),
        offset: 0,
        size: 0,
        label: String::new(),
    };
    let response: tonic::Response<tonic::Streaming<ReadContentResponse>> = grpc
        .server_streaming(
            tonic::Request::new(request),
            hyper::http::uri::PathAndQuery::from_static(READ_CONTENT),
            tonic::codec::ProstCodec::default(),
        )
        .await
        .map_err(|status| format!("cannot read '{digest}' from the BuildKit store: {status}"))?;
    let mut stream = response.into_inner();
    let mut bytes = Vec::new();
    while let Some(message) = stream
        .message()
        .await
        .map_err(|status| format!("cannot read '{digest}' from the BuildKit store: {status}"))?
    {
        bytes.extend_from_slice(&message.data);
    }
    Ok(bytes)
}

/// Rewrite a `moby` exporter to `image`, answering the tags the build should be stored under.
///
/// The message is edited **field by field at the protobuf wire level**, not decoded and re-encoded as
/// a whole: `SolveRequest` embeds `pb.Definition`s (the inline Dockerfile and context) whose nested
/// `map<string, OpMetadata>` a partial model would corrupt — measured as the frontend failing with
/// `failed to read dockerfile: open Dockerfile: no such file or directory`. Every field this build does
/// not change is copied byte for byte, so nothing upstream sends is lost.
///
/// `Ok(None)` means the message needed no change and the caller should forward the bytes it read
/// unchanged. A `Some` answer is the rewritten frame, with `Some(tags)` only when a **`moby` exporter**
/// was translated — that is the case whose result this proxy has to move into the harness store; a
/// solve that only had its host-network request dropped still means "hand the answer back untouched".
fn rewrite_solve(frame: &[u8]) -> Result<Option<(Vec<u8>, Option<Vec<String>>)>, String> {
    if frame.len() < 5 {
        return Err("the solve request is not a gRPC message".to_string());
    }
    // The gRPC frame is `[compressed: u8][length: u32 big-endian][message]`. A compressed message is
    // forwarded untouched: rewriting would mean inflating it, and a client that compresses a solve this
    // small is not one this build has to serve.
    if frame[0] != 0 {
        return Ok(None);
    }
    let length = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
    let Some(message) = frame.get(5..5 + length) else {
        return Err("the solve request is shorter than its gRPC frame claims".to_string());
    };
    let fields = scan_fields(message)?;

    let mut tags = Vec::new();
    let mut moby = false;
    let mut changed = false;
    let mut rewritten = Vec::with_capacity(message.len() + 8);
    for field in &fields {
        if field.tag == EXPORTERS && field.wire == LENGTH_DELIMITED {
            let mut exporter = Exporter::decode(field.value)
                .map_err(|err| format!("an exporter in the solve request is malformed: {err}"))?;
            if exporter.kind == MOBY_EXPORTER {
                exporter.kind = IMAGE_EXPORTER.to_string();
                // The `name` attribute carries the tags; the image stays in the daemon's content store
                // under them, and this proxy reads it back by digest.
                if let Some(name) = exporter.attrs.get("name") {
                    tags.extend(name.split(',').map(|tag| tag.trim().to_string()).filter(|tag| !tag.is_empty()));
                }
                moby = true;
                changed = true;
            }
            write_field(&mut rewritten, EXPORTERS, LENGTH_DELIMITED, &exporter.encode_to_vec());
        } else {
            rewritten.extend_from_slice(field.raw);
        }
    }
    if !changed {
        return Ok(None);
    }

    let mut framed = Vec::with_capacity(rewritten.len() + 5);
    framed.push(0);
    framed.extend_from_slice(&(rewritten.len() as u32).to_be_bytes());
    framed.extend_from_slice(&rewritten);
    Ok(Some((framed, moby.then_some(tags))))
}

/// One top-level protobuf field, with the exact bytes it occupied so an untouched field can be copied.
struct RawField<'a> {
    tag: u32,
    wire: u8,
    /// The length-delimited payload (empty for the other wire types).
    value: &'a [u8],
    /// The whole field, key included.
    raw: &'a [u8],
}

const EXPORTERS: u32 = 13;
const LENGTH_DELIMITED: u8 = 2;

/// Walk a protobuf message without interpreting it: tag, wire type, and the bytes to copy.
fn scan_fields(message: &[u8]) -> Result<Vec<RawField<'_>>, String> {
    let mut fields = Vec::new();
    let mut position = 0usize;
    while position < message.len() {
        let start = position;
        let key = read_varint(message, &mut position).ok_or("the solve request has a truncated field key")?;
        let tag = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        let value = match wire {
            0 => {
                read_varint(message, &mut position).ok_or("the solve request has a truncated varint")?;
                &message[position..position]
            }
            1 => {
                position += 8;
                message.get(position - 8..position).ok_or("the solve request has a truncated field")?
            }
            2 => {
                let length = read_varint(message, &mut position).ok_or("the solve request has a truncated length")?
                    as usize;
                let value = message.get(position..position + length).ok_or("the solve request has a truncated field")?;
                position += length;
                value
            }
            5 => {
                position += 4;
                message.get(position - 4..position).ok_or("the solve request has a truncated field")?
            }
            _ => return Err(format!("the solve request uses a protobuf wire type this build cannot copy ({wire})")),
        };
        fields.push(RawField { tag, wire, value, raw: &message[start..position] });
    }
    Ok(fields)
}

/// A base-128 varint, as protobuf writes field keys and lengths.
fn read_varint(buffer: &[u8], position: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = *buffer.get(*position)?;
        *position += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

/// Write one length-delimited field back, exactly as protobuf frames it.
fn write_field(out: &mut Vec<u8>, tag: u32, wire: u8, payload: &[u8]) {
    write_varint(out, (u64::from(tag) << 3) | u64::from(wire));
    write_varint(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A gRPC **trailers-only** response: `grpc-status` in the initial headers and no body, which is how a
/// server refuses a call before any message (the shape the client's gRPC stack reads).
fn trailers_only(code: u32, message: &str) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/grpc")
        .header("grpc-status", code.to_string())
        .header("grpc-message", percent_encode(message))
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// `grpc-message` is percent-encoded on the wire (gRPC's own rule for a text trailer).
fn percent_encode(message: &str) -> String {
    let mut encoded = String::with_capacity(message.len());
    for byte in message.bytes() {
        if byte.is_ascii_graphic() || byte == b' ' {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

// ------------------------------------------------------------------ the messages read at the wire level

/// `moby.buildkit.v1.Exporter` — the exporter list entry the rewrite edits.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Exporter {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(map = "string, string", tag = "2")]
    pub attrs: HashMap<String, String>,
}

/// `moby.buildkit.v1.SolveResponse` — read for `containerimage.digest`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct SolveResponse {
    #[prost(map = "string, string", tag = "1")]
    pub exporter_response: HashMap<String, String>,
}

/// `containerd.services.content.v1.ReadContentRequest`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ReadContentRequest {
    #[prost(string, tag = "1")]
    pub digest: String,
    #[prost(int64, tag = "2")]
    pub offset: i64,
    #[prost(int64, tag = "3")]
    pub size: i64,
    #[prost(string, tag = "4")]
    pub label: String,
}

/// `containerd.services.content.v1.ReadContentResponse`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ReadContentResponse {
    #[prost(int64, tag = "1")]
    pub offset: i64,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One length-delimited field, as the rewrite writes them.
    fn field(tag: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_field(&mut out, tag, LENGTH_DELIMITED, payload);
        out
    }

    /// A gRPC frame around one message.
    fn frame(message: &[u8]) -> Vec<u8> {
        let mut out = vec![0];
        out.extend_from_slice(&(message.len() as u32).to_be_bytes());
        out.extend_from_slice(message);
        out
    }

    /// The `moby` exporter becomes `image`, and **every other field keeps its exact bytes**.
    ///
    /// The last part is the regression: `SolveRequest` embeds `pb.Definition`s whose nested
    /// `map<string, OpMetadata>` a partial decode/re-encode model corrupted, which the frontend
    /// reported as `failed to read dockerfile: open Dockerfile: no such file or directory`.
    #[test]
    fn the_moby_exporter_becomes_image_and_every_other_field_is_copied() {
        // Field 10 is deliberately a message this proxy does not model: its bytes must survive.
        let nested: Vec<u8> = vec![0x0a, 0x03, b'a', b'b', b'c', 0x1a, 0x05, 1, 2, 3, 4, 5];
        let exporter = Exporter {
            kind: MOBY_EXPORTER.to_string(),
            attrs: HashMap::from([("name".to_string(), "probe-raw".to_string())]),
        };
        let mut message = Vec::new();
        message.extend(field(5, b"session-id"));
        message.extend(field(10, &nested));
        message.extend(field(EXPORTERS, &exporter.encode_to_vec()));

        let (rewritten, tags) = rewrite_solve(&frame(&message))
            .expect("the solve is well formed")
            .expect("a moby exporter was present");
        assert_eq!(tags, Some(vec!["probe-raw".to_string()]));
        assert_eq!(rewritten[0], 0, "the output is a gRPC frame");

        let fields = scan_fields(&rewritten[5..]).expect("the rewrite is well formed");
        assert_eq!(
            fields.iter().find(|field| field.tag == 5).expect("the session field").raw,
            field(5, b"session-id").as_slice(),
            "an untouched field is copied byte for byte"
        );
        assert_eq!(
            fields.iter().find(|field| field.tag == 10).expect("the frontend input").raw,
            field(10, &nested).as_slice(),
            "a nested message this proxy does not model is copied byte for byte"
        );
        let rewritten_exporter = Exporter::decode(
            fields.iter().find(|field| field.tag == EXPORTERS).expect("the exporter").value,
        )
        .expect("the exporter decodes");
        assert_eq!(rewritten_exporter.kind, IMAGE_EXPORTER);
        assert_eq!(rewritten_exporter.attrs.get("name").map(String::as_str), Some("probe-raw"));
    }

    /// A solve that is not a `moby` export and names no host network is forwarded untouched.
    #[test]
    fn a_solve_without_a_moby_exporter_is_left_alone() {
        let exporter = Exporter { kind: "local".to_string(), attrs: HashMap::new() };
        let mut message = Vec::new();
        message.extend(field(5, b"session-id"));
        message.extend(field(EXPORTERS, &exporter.encode_to_vec()));
        assert!(rewrite_solve(&frame(&message)).expect("the solve is well formed").is_none());
    }

    /// Protobuf varints and the gRPC frame lengths they carry round-trip.
    #[test]
    fn varints_round_trip_across_their_widths() {
        for value in [0u64, 1, 127, 128, 300, u32::MAX as u64, u64::from(u32::MAX) + 7] {
            let mut encoded = Vec::new();
            write_varint(&mut encoded, value);
            let mut position = 0;
            assert_eq!(read_varint(&encoded, &mut position), Some(value), "{value}");
            assert_eq!(position, encoded.len(), "{value} is read whole");
        }
    }

    /// A failed solve must be handed back, not imported.
    ///
    /// Regression: the status was not looked at, so a build that failed came back as *"the solve answer
    /// is not a gRPC message"* — BuildKit's own error (which is the only text that says **why**) was
    /// replaced by a store-side complaint about a message that was never going to arrive.
    #[test]
    fn the_grpc_status_is_read_from_the_trailers_then_the_headers() {
        let status = |value: &str| {
            let mut map = hyper::HeaderMap::new();
            map.insert("grpc-status", value.parse().expect("a header value"));
            map
        };
        assert_eq!(grpc_status(&hyper::HeaderMap::new(), None), 0, "a call with no status succeeded");
        assert_eq!(
            grpc_status(&hyper::HeaderMap::new(), Some(&status("1"))),
            1,
            "a failure in the trailers is a failure"
        );
        assert_eq!(grpc_status(&status("13"), None), 13, "a trailers-only answer carries it in the headers");
        assert_eq!(
            grpc_status(&status("13"), Some(&status("0"))),
            0,
            "the trailers win: that is where a unary call's status belongs"
        );
    }

    /// A **trailers-only** answer goes back exactly as it came.
    ///
    /// Regression, measured against a real `buildkitd`: a failed `Solve` answers `grpc-status: 2` in its
    /// headers with no body. Re-emitting that as an empty DATA frame ends the stream *without trailers*,
    /// and the client reports *"server closed the stream without sending trailers"* instead of the
    /// build's own error. The end of the stream has to ride the HEADERS frame.
    #[test]
    fn a_trailers_only_answer_ends_on_its_headers_frame() {
        use http_body::Body as _;
        let parts = Response::builder()
            .status(StatusCode::OK)
            .header("grpc-status", "2")
            .header("grpc-message", "the build failed")
            .body(())
            .expect("an empty response")
            .into_parts()
            .0;

        let answer = reframe(parts, axum::body::Bytes::new(), None);
        assert!(answer.body().is_end_stream(), "END_STREAM belongs on the HEADERS frame");
        assert_eq!(answer.headers().get("grpc-status").and_then(|value| value.to_str().ok()), Some("2"));
        assert_eq!(
            answer.headers().get("grpc-message").and_then(|value| value.to_str().ok()),
            Some("the build failed")
        );

        // A real answer (a body, or trailers) keeps its frames: that is the path a successful solve takes.
        let parts = Response::builder().status(StatusCode::OK).body(()).expect("an empty response").into_parts().0;
        let answer = reframe(parts, axum::body::Bytes::from_static(b"a solve response"), None);
        assert!(!answer.body().is_end_stream(), "the body is a DATA frame of its own");
    }
}
