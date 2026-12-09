//! A **read-only Docker Registry HTTP API V2 view** of one workspace's allowed images.
//!
//! This is the harness's half of the BuildKit store bridge (`specs/buildkit-support.md` §5.5): a
//! `buildkitd` in a workspace's network namespace asks this server for a manifest or a blob, and gets
//! only what that workspace is allowed to run. It is deliberately a *server* and not a proxy: nothing
//! here fetches from an upstream registry, so a repository the store does not hold has no answer.
//!
//! Four rules shape it:
//!
//! * **the allow list decides**, live: the caller hands in the workspace's [`AllowList`], and every
//!   request re-resolves it, so an operator who unticks an image stops serving it without a restart;
//! * **absent and disallowed are the same `404`**, so the server never tells a client which images
//!   exist but are not its own;
//! * **blobs are only reachable through an allowed image in the requested repository** — not by
//!   guessing a digest, which is what makes the content-addressed store safe to expose at all;
//! * **the digest we advertise is the digest of the bytes we serve.** The stored catalogue keeps the
//!   manifest's identity but not always its bytes, so the manifest is rebuilt from the configuration
//!   and layers and hashed here; a caller that asks for a digest we cannot reproduce gets `404`
//!   rather than bytes that do not match what it asked for.
//!
//! The HTTP is a minimal HTTP/1.1: `GET`/`HEAD` of the three routes a pull uses, `Connection: close`,
//! and no upload verbs at all. It is blocking on purpose — it runs as a plain thread beside `buildkitd`
//! inside the rootless network namespace, where an async runtime would be a dependency for nothing.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;

use crate::allow::AllowList;
use crate::digest::Digest;
use crate::image::ImageDocument;
use crate::store::ImageStore;

/// The Docker v2 manifest and configuration media types (the family a Docker-era image keeps).
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
/// The OCI manifest and configuration media types.
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
/// The version header every V2 answer carries.
const REGISTRY_VERSION: &str = "registry/2.0";

/// What a request produced: a status, the headers the registry API needs, and a body.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub content_type: Option<String>,
    /// `Docker-Content-Digest` — the digest of the body actually served, for a manifest.
    pub digest: Option<Digest>,
    pub body: ReplyBody,
}

/// Where a reply's bytes come from.
#[derive(Debug)]
pub enum ReplyBody {
    /// No body (`HEAD`, or an error status).
    Empty,
    /// A body held in memory (a manifest, the API version check).
    Bytes(Vec<u8>),
    /// A blob streamed straight from the store, with its size for `Content-Length`.
    Blob { path: PathBuf, size: u64 },
}

impl Reply {
    fn not_found() -> Reply {
        // One shape for "not here" and "not yours": the registry's own error document, and nothing
        // about the store behind it.
        Reply {
            status: 404,
            content_type: Some("application/json".to_string()),
            digest: None,
            body: ReplyBody::Bytes(br#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"not found"}]}"#.to_vec()),
        }
    }

    fn bad_request(message: &str) -> Reply {
        Reply {
            status: 400,
            content_type: Some("application/json".to_string()),
            digest: None,
            body: ReplyBody::Bytes(
                serde_json::to_vec(&serde_json::json!({
                    "errors": [{ "code": "UNSUPPORTED", "message": message }]
                }))
                .unwrap_or_else(|_| b"{}".to_vec()),
            ),
        }
    }

    fn unsupported(method: &str) -> Reply {
        Reply {
            status: 405,
            content_type: Some("application/json".to_string()),
            digest: None,
            body: ReplyBody::Bytes(
                serde_json::to_vec(&serde_json::json!({
                    "errors": [{ "code": "UNSUPPORTED", "message": format!("this registry serves GET and HEAD, not {method}") }]
                }))
                .unwrap_or_else(|_| b"{}".to_vec()),
            ),
        }
    }
}

/// The read-only registry: a store, and the images one workspace may pull from it.
#[derive(Debug, Clone)]
pub struct RegistryServer {
    store: ImageStore,
    allow: AllowList,
}

impl RegistryServer {
    /// A server over `store`, answering only for images `allow` resolves to.
    pub fn new(store: ImageStore, allow: AllowList) -> RegistryServer {
        RegistryServer { store, allow }
    }

    /// The images this workspace may pull: the allow list, resolved against the store **now**.
    ///
    /// Resolving per request is what makes revoking an image take effect without restarting the
    /// daemon; the store is small and the resolution is a listing plus a set lookup.
    fn allowed_images(&self) -> Result<Vec<ImageDocument>, String> {
        let resolution = self.allow.resolve(&self.store)?;
        Ok(self
            .store
            .list_images()?
            .into_iter()
            .filter(|image| resolution.allows(&image.id))
            .collect())
    }

    /// The manifest of `document`, rebuilt from what the store holds and hashed.
    ///
    /// The family follows the document's own: an image pulled from a Docker registry is answered with
    /// a Docker v2 manifest, an OCI one with an OCI manifest, so a client that cares about the media
    /// type sees what it expects. Layer media types are passed through exactly as stored.
    pub fn manifest_of(&self, document: &ImageDocument) -> Result<(Digest, Vec<u8>, &'static str), String> {
        let docker = is_docker_family(document);
        let (manifest_type, config_type) = if docker { (DOCKER_MANIFEST, DOCKER_CONFIG) } else { (OCI_MANIFEST, OCI_CONFIG) };
        let config_size = self.store.blob_size(&document.config)?;
        #[derive(serde::Serialize)]
        struct Descriptor<'a> {
            #[serde(rename = "mediaType")]
            media_type: &'a str,
            digest: String,
            size: u64,
        }
        #[derive(serde::Serialize)]
        struct Manifest<'a> {
            #[serde(rename = "schemaVersion")]
            schema_version: u32,
            #[serde(rename = "mediaType")]
            media_type: &'a str,
            config: Descriptor<'a>,
            layers: Vec<Descriptor<'a>>,
        }
        let manifest = Manifest {
            schema_version: 2,
            media_type: manifest_type,
            config: Descriptor { media_type: config_type, digest: document.config.to_string(), size: config_size },
            layers: document
                .layers
                .iter()
                .map(|layer| Descriptor {
                    media_type: &layer.media_type,
                    digest: layer.digest.to_string(),
                    size: layer.size,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|err| format!("cannot write the manifest: {err}"))?;
        let digest = Digest::of_bytes(&bytes);
        Ok((digest, bytes, manifest_type))
    }

    /// The image a `manifests/<reference>` request names, if this workspace may pull it.
    ///
    /// A tag is matched against the images **in that repository**, so a tag cannot be answered from
    /// another repository's image. A digest is accepted only when it is a manifest this server can
    /// reproduce byte for byte (see the module documentation): the stored manifest's own identity is
    /// not enough, because serving different bytes under it would be a lie a client verifies.
    fn resolve_manifest(&self, repository: &str, reference: &str) -> Result<Option<(ImageDocument, Digest, Vec<u8>, &'static str)>, String> {
        let images = self.allowed_images()?;
        let candidates: Vec<ImageDocument> = images
            .into_iter()
            .filter(|image| image.refs.iter().any(|known| known.path() == repository))
            .collect();
        if let Ok(digest) = Digest::parse(reference) {
            for document in candidates {
                let (built, bytes, media_type) = self.manifest_of(&document)?;
                if built == digest {
                    return Ok(Some((document, built, bytes, media_type)));
                }
            }
            return Ok(None);
        }
        for document in candidates {
            if document
                .refs
                .iter()
                .any(|known| known.path() == repository && known.tag() == reference)
            {
                let (built, bytes, media_type) = self.manifest_of(&document)?;
                return Ok(Some((document, built, bytes, media_type)));
            }
        }
        Ok(None)
    }

    /// The blob a `blobs/<digest>` request names, if an allowed image in that repository carries it.
    fn resolve_blob(&self, repository: &str, digest: &Digest) -> Result<Option<u64>, String> {
        for document in self.allowed_images()? {
            if !document.refs.iter().any(|known| known.path() == repository) {
                continue;
            }
            if document.blobs().any(|blob| blob == digest) {
                return self.store.blob_size(digest).map(Some);
            }
        }
        Ok(None)
    }

    /// Answer one request: the whole surface, in one place, so the socket loop and the tests agree.
    pub fn handle(&self, method: &str, path: &str) -> Reply {
        if method != "GET" && method != "HEAD" {
            return Reply::unsupported(method);
        }
        // A query — BuildKit sends `?ns=<original registry>` — names nothing here.
        let path = path.split(['?', '#']).next().unwrap_or(path);
        if path == "/v2" || path == "/v2/" {
            return Reply {
                status: 200,
                content_type: Some("application/json".to_string()),
                digest: None,
                body: ReplyBody::Bytes(b"{}".to_vec()),
            };
        }
        let Some(rest) = path.strip_prefix("/v2/") else {
            return Reply::not_found();
        };
        if let Some((repository, reference)) = split_tail(rest, "/manifests/") {
            return match self.resolve_manifest(repository, reference) {
                Ok(Some((_document, digest, bytes, media_type))) => Reply {
                    status: 200,
                    content_type: Some(media_type.to_string()),
                    digest: Some(digest),
                    body: ReplyBody::Bytes(bytes),
                },
                Ok(None) => Reply::not_found(),
                Err(err) => Reply::bad_request(&err),
            };
        }
        if let Some((repository, reference)) = split_tail(rest, "/blobs/") {
            let digest = match Digest::parse(reference) {
                Ok(digest) => digest,
                Err(_) => return Reply::not_found(),
            };
            return match self.resolve_blob(repository, &digest) {
                Ok(Some(size)) => Reply {
                    status: 200,
                    content_type: Some("application/octet-stream".to_string()),
                    digest: None,
                    body: ReplyBody::Blob { path: self.store.blob_path(&digest), size },
                },
                Ok(None) => Reply::not_found(),
                Err(err) => Reply::bad_request(&err),
            };
        }
        Reply::not_found()
    }

    /// Serve until the listener dies, one thread per connection.
    ///
    /// A `buildkitd` fetching an image's layers opens several connections at once, so the accept loop
    /// must not serialize them; each reply is written and the connection closed, so a thread lives for
    /// one request.
    pub fn serve(self: Arc<Self>, listener: TcpListener) -> Result<(), String> {
        for accepted in listener.incoming() {
            match accepted {
                Ok(stream) => {
                    let server = Arc::clone(&self);
                    std::thread::spawn(move || {
                        let _ = server.serve_one(stream);
                    });
                }
                Err(err) => return Err(format!("the registry stopped accepting connections: {err}")),
            }
        }
        Ok(())
    }

    /// One request on one connection.
    pub fn serve_one(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Ok(());
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        // Drain the headers; nothing in them changes the answer (the `Accept` list is honoured by
        // answering with the document's own manifest family, which every client accepts).
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 || header == "\r\n" || header == "\n" {
                break;
            }
        }
        let reply = self.handle(&method, &path);
        let head_only = method == "HEAD";
        let length = match &reply.body {
            ReplyBody::Empty => 0u64,
            ReplyBody::Bytes(bytes) => bytes.len() as u64,
            ReplyBody::Blob { size, .. } => *size,
        };
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nDocker-Distribution-Api-Version: {REGISTRY_VERSION}\r\nContent-Length: {length}\r\nConnection: close\r\n",
            reply.status,
            reason(reply.status),
        );
        if let Some(content_type) = &reply.content_type {
            head.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        if let Some(digest) = &reply.digest {
            head.push_str(&format!("Docker-Content-Digest: {digest}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        if head_only {
            stream.flush()?;
            return Ok(());
        }
        match reply.body {
            ReplyBody::Empty => {}
            ReplyBody::Bytes(bytes) => stream.write_all(&bytes)?,
            ReplyBody::Blob { path, .. } => {
                let mut file = std::fs::File::open(&path)?;
                let mut buffer = vec![0u8; 1 << 16];
                loop {
                    match file.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => stream.write_all(&buffer[..read])?,
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        stream.flush()?;
        Ok(())
    }

    /// Bind `127.0.0.1:port` and answer on it. `port` 0 asks the kernel for a free one.
    pub fn listen(port: u16) -> Result<(TcpListener, u16), String> {
        let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|err| format!("cannot bind the registry to 127.0.0.1:{port}: {err}"))?;
        let bound = listener.local_addr().map_err(|err| format!("the registry has no address: {err}"))?.port();
        Ok((listener, bound))
    }
}

/// Whether an image's media types are the Docker v2 family rather than OCI's.
fn is_docker_family(document: &ImageDocument) -> bool {
    document.media_type.contains("docker") || document.layers.iter().any(|layer| layer.media_type.contains("docker"))
}

/// Split `/v2/<repository>/<marker><reference>` at the **last** marker, because a repository may
/// itself contain a path segment named like the marker (`…/manifests/…` is not a repository).
fn split_tail<'a>(rest: &'a str, marker: &str) -> Option<(&'a str, &'a str)> {
    let index = rest.rfind(marker)?;
    let repository = &rest[..index];
    let reference = &rest[index + marker.len()..];
    if repository.is_empty() || reference.is_empty() || reference.contains('/') {
        return None;
    }
    Some((repository, reference))
}

/// The reason phrase for the few statuses this server produces.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageConfig, ImageRef, Layer, Platform};

    /// An image with one layer, tagged into `store`, in the media-type family asked for.
    ///
    /// The configuration and the layer carry the tag in their bytes: two fixture images must not share
    /// a blob by accident, or a test about "another image's blob" would be testing nothing.
    fn an_image(store: &ImageStore, tag: &str, family: &str) -> ImageDocument {
        let config = store
            .put_blob_bytes(format!("{{\"architecture\":\"amd64\",\"tag\":\"{tag}\"}}").as_bytes())
            .expect("a config blob");
        let layer_bytes = format!("a layer for {tag}").into_bytes();
        let layer = store.put_blob_bytes(&layer_bytes).expect("a layer blob");
        let (manifest_type, layer_type) = if family == "docker" {
            (DOCKER_MANIFEST, "application/vnd.docker.image.rootfs.diff.tar.gzip")
        } else {
            (OCI_MANIFEST, "application/vnd.oci.image.layer.v1.tar+gzip")
        };
        let mut document = ImageDocument::new(
            Digest::of_bytes(format!("manifest:{tag}").as_bytes()),
            manifest_type,
            Platform::host(),
            config,
            ImageConfig { cmd: vec!["/bin/true".to_string()], ..ImageConfig::default() },
            vec![Layer { digest: layer, size: layer_bytes.len() as u64, media_type: layer_type.to_string() }],
            "docker.io",
        );
        document.add_ref(ImageRef::parse(tag).expect("a reference"));
        store.put_image(&document).expect("the image");
        document
    }

    fn allowed(store: &ImageStore, tags: &[&str]) -> AllowList {
        let mut list = AllowList::new();
        for tag in tags {
            list.add(store, tag).expect("an allowed image");
        }
        list
    }

    fn body_of(reply: &Reply) -> &[u8] {
        match &reply.body {
            ReplyBody::Bytes(bytes) => bytes,
            other => panic!("expected an in-memory body, got {other:?}"),
        }
    }

    #[test]
    fn an_allowed_tag_answers_its_manifest_and_its_blobs() {
        let root = crate::scratch("registry-allowed");
        let store = ImageStore::new(&root);
        let image = an_image(&store, "alpine:3.20", "oci");
        let server = RegistryServer::new(store.clone(), allowed(&store, &["alpine:3.20"]));

        let reply = server.handle("GET", "/v2/library/alpine/manifests/3.20");
        assert_eq!(reply.status, 200, "{reply:?}");
        assert_eq!(reply.content_type.as_deref(), Some(OCI_MANIFEST));
        let digest = reply.digest.clone().expect("the digest of the bytes served");
        assert_eq!(digest, Digest::of_bytes(body_of(&reply)), "the advertised digest is the body's");
        let manifest: serde_json::Value = serde_json::from_slice(body_of(&reply)).expect("a JSON manifest");
        assert_eq!(manifest["schemaVersion"], 2);
        assert_eq!(manifest["config"]["digest"], image.config.to_string());
        assert_eq!(manifest["layers"][0]["digest"], image.layers[0].digest.to_string());
        assert_eq!(manifest["layers"][0]["size"], image.layers[0].size);

        // The by-digest request a client makes after the tag resolves is answered with the same bytes.
        let again = server.handle("GET", &format!("/v2/library/alpine/manifests/{digest}"));
        assert_eq!(again.status, 200, "{again:?}");
        assert_eq!(body_of(&again), body_of(&reply));

        // The manifest's own identity is not reproducible as bytes, so asking for it is a 404 rather
        // than a body that does not hash to what was asked for.
        let by_identity = server.handle("GET", &format!("/v2/library/alpine/manifests/{}", image.id));
        assert_eq!(by_identity.status, 404);

        // The configuration and the layer come back byte for byte.
        for (digest, expected) in [
            (&image.config, format!("{{\"architecture\":\"amd64\",\"tag\":\"alpine:3.20\"}}").into_bytes()),
            (&image.layers[0].digest, b"a layer for alpine:3.20".to_vec()),
        ] {
            let reply = server.handle("GET", &format!("/v2/library/alpine/blobs/{digest}"));
            assert_eq!(reply.status, 200, "{reply:?}");
            match reply.body {
                ReplyBody::Blob { path, size } => {
                    assert_eq!(size, expected.len() as u64);
                    assert_eq!(std::fs::read(path).expect("the blob"), expected);
                }
                other => panic!("expected a streamed blob, got {other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_workspace_is_shown_only_what_it_may_run() {
        let root = crate::scratch("registry-filtered");
        let store = ImageStore::new(&root);
        an_image(&store, "alpine:3.20", "oci");
        let ubuntu = an_image(&store, "ubuntu:24.04", "oci");
        let server = RegistryServer::new(store.clone(), allowed(&store, &["alpine:3.20"]));

        assert_eq!(server.handle("GET", "/v2/library/alpine/manifests/3.20").status, 200);
        // Not allowed: the same shape of answer an image that is not in the store gets, so the store's
        // contents are not disclosed.
        assert_eq!(server.handle("GET", "/v2/library/ubuntu/manifests/24.04").status, 404);
        // Allowed image, wrong tag.
        assert_eq!(server.handle("GET", "/v2/library/alpine/manifests/3.19").status, 404);
        // A disallowed image's blobs are unreachable, by digest and through another repository.
        assert_eq!(
            server.handle("GET", &format!("/v2/library/ubuntu/blobs/{}", ubuntu.layers[0].digest)).status,
            404
        );
        assert_eq!(
            server.handle("GET", &format!("/v2/library/alpine/blobs/{}", ubuntu.layers[0].digest)).status,
            404,
            "an allowed repository is not a licence for another image's blob"
        );

        // An empty allow list answers nothing at all.
        let nothing = RegistryServer::new(store.clone(), AllowList::new());
        assert_eq!(nothing.handle("GET", "/v2/library/alpine/manifests/3.20").status, 404);
        assert_eq!(nothing.handle("GET", &format!("/v2/library/alpine/blobs/{}", ubuntu.config)).status, 404);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_manifest_family_follows_the_image_it_came_from() {
        let root = crate::scratch("registry-family");
        let store = ImageStore::new(&root);
        let docker = an_image(&store, "library/busybox:1", "docker");
        let server = RegistryServer::new(store.clone(), allowed(&store, &["library/busybox:1"]));
        let reply = server.handle("GET", "/v2/library/busybox/manifests/1");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.content_type.as_deref(), Some(DOCKER_MANIFEST));
        let manifest: serde_json::Value = serde_json::from_slice(body_of(&reply)).expect("a JSON manifest");
        assert_eq!(manifest["config"]["mediaType"], DOCKER_CONFIG);
        assert_eq!(manifest["layers"][0]["mediaType"], "application/vnd.docker.image.rootfs.diff.tar.gzip");
        assert_eq!(manifest["config"]["digest"], docker.config.to_string());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_read_verbs_are_served_and_the_version_check_answers() {
        let root = crate::scratch("registry-verbs");
        let store = ImageStore::new(&root);
        an_image(&store, "alpine:3.20", "oci");
        let server = RegistryServer::new(store.clone(), allowed(&store, &["alpine:3.20"]));

        let ping = server.handle("GET", "/v2/");
        assert_eq!(ping.status, 200);
        assert_eq!(body_of(&ping), b"{}");
        assert_eq!(server.handle("GET", "/v2").status, 200);

        // A build never pushes through this door: the upload verbs are refused by name.
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let reply = server.handle(method, "/v2/library/alpine/blobs/uploads/");
            assert_eq!(reply.status, 405, "{method} {reply:?}");
        }
        // Anything outside the three routes is a 404, including a repository traversal attempt.
        assert_eq!(server.handle("GET", "/v1/images/json").status, 404);
        assert_eq!(server.handle("GET", "/v2/library/alpine/tags/list").status, 404);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_http_framing_is_a_real_registry_answer() {
        use std::io::{BufRead, BufReader, Write};

        let root = crate::scratch("registry-http");
        let store = ImageStore::new(&root);
        an_image(&store, "alpine:3.20", "oci");
        let server = Arc::new(RegistryServer::new(store.clone(), allowed(&store, &["alpine:3.20"])));
        let (listener, port) = RegistryServer::listen(0).expect("a loopback listener");
        let answering = Arc::clone(&server);
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = answering.serve_one(stream);
            }
        });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the registry");
        stream
            .write_all(b"GET /v2/library/alpine/manifests/3.20 HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: application/vnd.oci.image.manifest.v1+json\r\n\r\n")
            .expect("write the request");
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).expect("the status line");
        assert!(status.starts_with("HTTP/1.1 200 OK"), "{status}");
        let mut length = 0usize;
        let mut version = String::new();
        let mut digest = String::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).expect("a header");
            if header == "\r\n" {
                break;
            }
            let lower = header.to_ascii_lowercase();
            if let Some(value) = lower.strip_prefix("content-length:") {
                length = value.trim().parse().expect("a content length");
            }
            if let Some(value) = header.strip_prefix("Docker-Distribution-Api-Version:") {
                version = value.trim().to_string();
            }
            if let Some(value) = header.strip_prefix("Docker-Content-Digest:") {
                digest = value.trim().to_string();
            }
        }
        assert_eq!(version, REGISTRY_VERSION);
        assert!(digest.starts_with("sha256:"), "{digest}");
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).expect("the body");
        assert_eq!(Digest::of_bytes(&body).to_string(), digest, "the framed body hashes to the header's digest");
        handle.join().expect("the serving thread");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_head_answers_the_headers_without_a_body() {
        use std::io::{BufRead, BufReader, Write};

        let root = crate::scratch("registry-head");
        let store = ImageStore::new(&root);
        an_image(&store, "alpine:3.20", "oci");
        let server = Arc::new(RegistryServer::new(store.clone(), allowed(&store, &["alpine:3.20"])));
        let (listener, port) = RegistryServer::listen(0).expect("a loopback listener");
        let answering = Arc::clone(&server);
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = answering.serve_one(stream);
            }
        });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the registry");
        stream
            .write_all(b"HEAD /v2/library/alpine/manifests/3.20 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .expect("write the request");
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).expect("the status line");
        assert!(status.starts_with("HTTP/1.1 200 OK"), "{status}");
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).expect("a header");
            if header == "\r\n" {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().expect("a content length");
            }
        }
        assert!(length > 0, "a HEAD still names the size the GET would send");
        let mut peek = [0u8; 1];
        let read = reader.read(&mut peek).unwrap_or(0);
        assert_eq!(read, 0, "a HEAD carries no body");
        handle.join().expect("the serving thread");
        let _ = std::fs::remove_dir_all(root);
    }
}
