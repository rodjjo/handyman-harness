//! The **registry v2 client**: enough of the protocol to pull an image into the store, and no more.
//!
//! A pull is four steps, in the order that makes a failure harmless:
//!
//! 1. **the manifest** — `GET /v2/<name>/manifests/<ref>` with an `Accept` naming every manifest and
//!    index type. An **index** (a manifest list) is resolved to the entry whose platform is this host's
//!    and fetched again by digest; a single manifest is used as it comes. Its digest is the image's
//!    identity, so a registry that sends a `Docker-Content-Digest` disagreeing with the bytes it just
//!    sent is refused rather than believed;
//! 2. **the configuration** — the blob the manifest names, streamed into the store and parsed into the
//!    summary a container needs (`parse_oci_config`), which is also where a single-arch manifest's
//!    platform comes from;
//! 3. **the layers**, in order — each one skipped when the store already has it (a re-pull of the same
//!    image downloads nothing), otherwise streamed into `incoming/` and renamed into place once its
//!    digest is known. A layer whose bytes or length disagree with what the manifest declared is
//!    refused, and no image is committed;
//! 4. **the document** — written last, so the store's own rule ("an image that exists can be run") holds
//!    across a pull that dies at any point.
//!
//! Everything here is the *transport*; the caller (the admin surface) decides who may pull and what a
//! registry's credentials are.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

use crate::digest::Digest;
use crate::image::{parse_oci_config, ImageDocument, ImageRef, Layer, Platform};
use crate::store::ImageStore;

/// What a client asks for when it reads a manifest: every shape a registry might answer with.
pub const ACCEPT_MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// The media types that mean "this is a list of manifests, choose one".
const INDEX_TYPES: [&str; 2] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

/// The registry a bare name means, and the host its API actually lives on (Docker Hub's registry API
/// is not on `docker.io`).
const DEFAULT_REGISTRY: &str = "registry-1.docker.io";

/// Credentials for a registry, already resolved from the harness's environment by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryCredentials {
    pub username: String,
    pub password: String,
}

/// What a pull did, for the API's answer and the log.
#[derive(Debug, Clone)]
pub struct PullReport {
    /// The image as it is now in the catalogue.
    pub document: ImageDocument,
    /// The tag that was pulled.
    pub reference: ImageRef,
    /// The image the tag pointed at before, when this pull moved it.
    pub moved_from: Option<Digest>,
    /// Layers that were already in the store and were not downloaded again.
    pub reused_blobs: usize,
    /// Layers that were downloaded.
    pub stored_blobs: usize,
}

/// What a push did, for the caller's answer and the log.
#[derive(Debug, Clone)]
pub struct PushReport {
    /// The tag that was pushed.
    pub reference: ImageRef,
    /// The manifest's digest at the registry (the bytes that were written there).
    pub digest: Digest,
    /// Blobs the registry did not have and this push uploaded.
    pub blobs_uploaded: usize,
    /// Blobs the registry already had, so nothing was sent (`HEAD` answered).
    pub blobs_reused: usize,
}

/// The registry v2 client.
pub struct RegistryClient {
    client: reqwest::Client,
    /// Bearer tokens, by registry host. One pull touches one repository, so a host is the key; a token
    /// that turns out to be for another scope is refused by the registry and re-fetched, which is why
    /// this can be this simple.
    tokens: Mutex<HashMap<String, String>>,
}

impl RegistryClient {
    /// A client with the deployment's default patience: a pull may move gigabytes, so the total timeout
    /// is generous while a connection that never answers is given up on quickly.
    pub fn new() -> Result<RegistryClient, String> {
        RegistryClient::with_timeout(Duration::from_secs(30 * 60))
    }

    /// A client whose whole request may take at most `timeout`.
    pub fn with_timeout(timeout: Duration) -> Result<RegistryClient, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(timeout)
            .user_agent(concat!("handyman-harness/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| format!("cannot build the registry client: {err}"))?;
        Ok(RegistryClient { client, tokens: Mutex::new(HashMap::new()) })
    }

    /// Pull `reference` into `store`, resolving the platform `wanted` and using `credentials` when the
    /// registry asks for them.
    pub async fn pull(
        &self,
        store: &ImageStore,
        reference: &ImageRef,
        wanted: &Platform,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<PullReport, String> {
        // §13.9 first: a registry the operator did not declare is refused before a socket is opened.
        store.registry_gate(reference)?;
        let base = api_base(reference);
        let registry = api_host(reference);

        // 1. The manifest (through the index, when there is one).
        let (manifest_type, manifest_bytes, manifest_digest) =
            self.fetch_manifest(&base, reference.tag(), credentials).await?;
        let manifest = Manifest::parse(&manifest_bytes, &manifest_type)
            .map_err(|err| format!("'{reference}' answered a manifest we cannot read: {err}"))?;
        let (manifest_type, manifest_bytes, manifest_digest, platform) = if manifest.is_index() {
            let chosen = manifest.choose(wanted).ok_or_else(|| {
                format!(
                    "'{reference}' has no manifest for {} (it offers {})",
                    wanted.key(),
                    manifest.platforms().join(", ")
                )
            })?;
            let (media_type, bytes, digest) = self.fetch_manifest(&base, &chosen.digest.to_string(), credentials).await?;
            let platform = chosen.platform.clone().unwrap_or_else(Platform::host);
            (media_type, bytes, digest, platform)
        } else {
            (manifest_type, manifest_bytes, manifest_digest, wanted.clone())
        };
        let manifest = Manifest::parse(&manifest_bytes, &manifest_type)
            .map_err(|err| format!("'{reference}' answered a manifest we cannot read: {err}"))?;
        let config_descriptor = manifest.config.clone().ok_or_else(|| {
            format!("'{reference}' has no image configuration, so there is nothing to run (it is an index or an artifact)")
        })?;

        // 2. The configuration: what a container needs, and the platform when no index said which.
        let (config_digest, config_bytes) = self.fetch_blob(&base, &config_descriptor, credentials).await?;
        // The configuration is a blob like any other: it goes into the store (named by its own bytes,
        // which `fetch_blob` has already checked against the descriptor) before the document that names
        // it, or `put_image` would refuse an image whose configuration is missing.
        store.put_blob_bytes(&config_bytes)?;
        let (config_body, declared_platform) = parse_oci_config(&config_bytes)?;
        let platform = match declared_platform {
            Some(declared) if !declared.satisfies(wanted) && !wanted.satisfies(&declared) => {
                return Err(format!(
                    "'{reference}' is built for {} and this host is {} (pull a platform it publishes, or run it elsewhere)",
                    declared.key(),
                    wanted.key()
                ));
            }
            Some(declared) => declared,
            None => platform,
        };

        // 3. The layers, in order — skipped when the store already has them.
        let mut layers = Vec::new();
        let mut stored_blobs = 0;
        let mut reused_blobs = 0;
        for descriptor in &manifest.layers {
            let layer = self.layer(store, &base, descriptor, credentials).await?;
            if layer.1 {
                reused_blobs += 1;
            } else {
                stored_blobs += 1;
            }
            layers.push(layer.0);
        }

        // The **manifest** itself goes into the store too: it is content-addressed like everything else,
        // its digest is the document's id, and a push replays exactly these bytes rather than inventing
        // an equivalent manifest with a different digest.
        store.put_blob_bytes(&manifest_bytes)?;

        // 4. The document, last: an image in the catalogue is an image whose bytes are all there.
        let document = ImageDocument::new(
            manifest_digest,
            manifest_type,
            platform,
            config_digest,
            config_body,
            layers,
            registry,
        );
        store.put_image(&document)?;
        let moved_from = store.add_ref(&document.id, reference.clone())?;
        // Read the document back: `add_ref` rewrote it with the tag, and the report should be what the
        // catalogue holds now rather than what was built a moment before.
        let document = store.get_image(&document.id)?;
        harness_log::info(
            "harness-docker-images",
            format!(
                "pulled {reference} ({}) — {stored_blobs} layer(s) downloaded, {reused_blobs} already in the store",
                document.id
            ),
        );
        Ok(PullReport { document, reference: reference.clone(), moved_from, reused_blobs, stored_blobs })
    }

    // ------------------------------------------------------------------ the protocol

    /// Read a manifest by tag or digest, answering its media type, its bytes and its digest.
    async fn fetch_manifest(
        &self,
        base: &str,
        reference: &str,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<(String, Vec<u8>, Digest), String> {
        let url = format!("{base}/manifests/{reference}");
        let response = self.get(&url, Some(ACCEPT_MANIFESTS), credentials).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_sentence(&url, status));
        }
        let media_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or(value).trim().to_string())
            .unwrap_or_default();
        // A registry that says what the bytes hash to is checked against what they hash to: the header
        // is a claim, and the digest is the identity every later step depends on.
        let claimed = response
            .headers()
            .get("docker-content-digest")
            .and_then(|value| value.to_str().ok())
            .map(Digest::parse)
            .transpose()?;
        let bytes = response.bytes().await.map_err(|err| format!("cannot read '{url}': {err}"))?.to_vec();
        let digest = Digest::of_bytes(&bytes);
        if let Some(claimed) = claimed {
            if claimed != digest {
                return Err(format!(
                    "'{url}' says the manifest is {claimed} but the bytes it sent hash to {digest}"
                ));
            }
        }
        Ok((media_type, bytes, digest))
    }

    /// Download one blob into the store, answering its digest and its bytes.
    /// Push `document` to its registry as `reference` (a tag), uploading only what the registry lacks.
    ///
    /// The order is the protocol's: every blob the manifest names is `HEAD`ed first — a registry that
    /// already has a layer is not sent it again, which is what makes pushing a second tag of the same
    /// image nearly free — then the manifest is `PUT`, which is the step that makes the image exist under
    /// that name. The manifest is **the image's own bytes** when the store has them (a pull keeps them
    /// now); an image that arrived before that is pushed as the equivalent OCI manifest built from its
    /// document, and the sentence says so, because the digest the registry ends up with would otherwise
    /// differ from the local one for a reason nobody could see.
    pub async fn push(
        &self,
        store: &ImageStore,
        document: &ImageDocument,
        reference: &ImageRef,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<PushReport, String> {
        // The same declaration decides where an image may go: a push is a pull's mirror image (§13.9).
        store.registry_gate(reference)?;
        let base = api_base(reference);
        let mut blobs_uploaded = 0;
        let mut blobs_reused = 0;
        for blob in document.blobs() {
            let url = format!("{base}/blobs/{blob}");
            let response = self
                .authorized(reqwest::Method::HEAD, &url, None, Payload::Nothing, None, credentials)
                .await?;
            let status = response.status();
            if status.is_success() {
                blobs_reused += 1;
                continue;
            }
            if status != reqwest::StatusCode::NOT_FOUND {
                return Err(status_sentence(&url, status));
            }
            self.upload_blob(&base, store, blob, credentials).await?;
            blobs_uploaded += 1;
        }

        let (manifest, media_type, synthesised) = self.manifest_for(store, document)?;
        if synthesised {
            harness_log::warn(
                "harness-docker-images",
                format!("pushing {reference} as a manifest built from its document: the store has no manifest bytes for it"),
            );
        }
        let url = format!("{base}/manifests/{}", reference.tag());
        let response = self
            .authorized(reqwest::Method::PUT, &url, None, Payload::Bytes(&manifest), Some(&media_type), credentials)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_sentence(&url, status));
        }
        let digest = Digest::of_bytes(&manifest);
        harness_log::info(
            "harness-docker-images",
            format!("pushed {reference} ({digest}) — {blobs_uploaded} blob(s) uploaded, {blobs_reused} already there"),
        );
        Ok(PushReport { reference: reference.clone(), digest, blobs_uploaded, blobs_reused })
    }

    /// The manifest bytes to push: the image's own when the store holds them, and the equivalent OCI
    /// manifest when it does not (with `true` so the caller can say so).
    fn manifest_for(&self, store: &ImageStore, document: &ImageDocument) -> Result<(Vec<u8>, String, bool), String> {
        let path = store.blob_path(&document.id);
        if let Ok(bytes) = std::fs::read(&path) {
            if !bytes.is_empty() {
                return Ok((bytes, document.media_type.clone(), false));
            }
        }
        let config_size = store.blob_size(&document.config)?;
        let (_, bytes) = crate::archive::synthesise_manifest(&document.config, config_size, &document.layers)?;
        Ok((bytes, crate::archive::OCI_MANIFEST.to_string(), true))
    }

    /// Upload one blob: initiate an upload, send the bytes in chunks, then close it with the digest.
    ///
    /// The chunks are the protocol's own flow (`POST …/blobs/uploads/` → `PATCH` … → `PUT
    /// <location>?digest=…`), and they are what keeps a layer out of memory: this client's HTTP body comes
    /// from bytes it already holds, so a whole layer in one body would be a layer in RAM. 8 MiB at a time
    /// is what every registry accepts, and each `PATCH` may answer an updated `Location`, which is
    /// followed when it does.
    async fn upload_blob(
        &self,
        base: &str,
        store: &ImageStore,
        blob: &Digest,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<(), String> {
        let start = format!("{base}/blobs/uploads/");
        let response = self
            .authorized(reqwest::Method::POST, &start, None, Payload::Nothing, None, credentials)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_sentence(&start, status));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .ok_or_else(|| format!("'{start}' accepted the upload but named no location"))?;
        let location = absolute_location(&location, base);
        const CHUNK: usize = 8 * 1024 * 1024;
        let path = store.blob_path(blob);
        let mut file =
            std::fs::File::open(&path).map_err(|err| format!("cannot read the layer {}: {err}", path.display()))?;
        let mut location = location;
        loop {
            let mut buffer = vec![0u8; CHUNK];
            let read = std::io::Read::read(&mut file, &mut buffer)
                .map_err(|err| format!("cannot read the layer {}: {err}", path.display()))?;
            if read == 0 {
                break;
            }
            buffer.truncate(read);
            let response = self
                .authorized(
                    reqwest::Method::PATCH,
                    &location,
                    None,
                    Payload::Bytes(&buffer),
                    Some("application/octet-stream"),
                    credentials,
                )
                .await?;
            let status = response.status();
            if !status.is_success() {
                return Err(status_sentence(&location, status));
            }
            // A registry may answer where the upload continues; the next chunk goes there.
            if let Some(next) = response.headers().get(reqwest::header::LOCATION).and_then(|value| value.to_str().ok()) {
                location = absolute_location(next, base);
            }
        }
        let separator = if location.contains('?') { '&' } else { '?' };
        let url = format!("{location}{separator}digest={blob}");
        let response = self
            .authorized(reqwest::Method::PUT, &url, None, Payload::Nothing, None, credentials)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_sentence(&url, status));
        }
        Ok(())
    }

    async fn fetch_blob(
        &self,
        base: &str,
        descriptor: &Descriptor,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<(Digest, Vec<u8>), String> {
        let url = format!("{base}/blobs/{}", descriptor.digest);
        let response = self.get(&url, None, credentials).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_sentence(&url, status));
        }
        let bytes = response.bytes().await.map_err(|err| format!("cannot read '{url}': {err}"))?.to_vec();
        let digest = Digest::of_bytes(&bytes);
        if digest != descriptor.digest {
            return Err(format!(
                "the blob {url} does not match the digest the manifest declares: it is {digest}, not {}",
                descriptor.digest
            ));
        }
        Ok((digest, bytes))
    }

    /// Stream one layer into the store, skipping it when it is already there.
    ///
    /// The answer is the layer's catalogue entry and whether it was reused. A blob already in the store
    /// is trusted when its size matches what the manifest declared — blobs are written once, renamed
    /// into place and stored read-only, so a re-pull of an image costs a request per layer and no bytes
    /// at all.
    async fn layer(
        &self,
        store: &ImageStore,
        base: &str,
        descriptor: &Descriptor,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<(Layer, bool), String> {
        if store.has_blob(&descriptor.digest) {
            let size = store.blob_size(&descriptor.digest)?;
            if descriptor.size == 0 || size == descriptor.size {
                return Ok((
                    Layer { digest: descriptor.digest.clone(), size, media_type: descriptor.media_type.clone() },
                    true,
                ));
            }
            harness_log::warn(
                "harness-docker-images",
                format!(
                    "the stored blob {} is {size} bytes where the manifest declares {}; downloading it again",
                    descriptor.digest, descriptor.size
                ),
            );
        }
        let url = format!("{base}/blobs/{}", descriptor.digest);
        let mut response = self.get(&url, None, credentials).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_sentence(&url, status));
        }
        let mut writer = store.begin_blob()?;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(err) = writer.write(&chunk) {
                        writer.abandon();
                        return Err(err);
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let message = format!("the download of {url} broke: {err}");
                    writer.abandon();
                    return Err(message);
                }
            }
        }
        let written = writer.written();
        let (digest, _) = writer.finish()?;
        if digest != descriptor.digest {
            // The bytes are stored under the digest they *do* have (harmless, and collectable), and the
            // image is refused: a layer that is not what the manifest named is not this image.
            return Err(format!(
                "the layer {url} does not match the digest the manifest declares: it is {digest}, not {}",
                descriptor.digest
            ));
        }
        if descriptor.size > 0 && written != descriptor.size {
            return Err(format!(
                "the layer {url} is {written} bytes where the manifest declares {}",
                descriptor.size
            ));
        }
        Ok((
            Layer { digest, size: written, media_type: descriptor.media_type.clone() },
            false,
        ))
    }

    // ------------------------------------------------------------------ HTTP, with authorization

    /// A GET that answers a 401 by authorizing and trying once more.
    async fn get(
        &self,
        url: &str,
        accept: Option<&str>,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<reqwest::Response, String> {
        self.authorized(reqwest::Method::GET, url, accept, Payload::Nothing, None, credentials).await
    }

    /// One request through the registry's authorization flow: send it, and on a `401` answer the
    /// challenge (a token from its realm, or Basic with the deployment's credentials) and send it **once
    /// more**. Every verb goes through here, so a push is authorized exactly as a pull is.
    async fn authorized(
        &self,
        method: reqwest::Method,
        url: &str,
        accept: Option<&str>,
        payload: Payload<'_>,
        content_type: Option<&str>,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<reqwest::Response, String> {
        let token = self.cached_token(url);
        let response = self
            .send_once(method.clone(), url, accept, token.as_deref(), credentials, false, payload, content_type)
            .await?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let challenge = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let Some(challenge) = challenge else {
            return Err(format!("'{url}' needs credentials and did not say which kind"));
        };
        if challenge.trim_start().to_ascii_lowercase().starts_with("basic") {
            if credentials.is_none() {
                return Err(format!("'{url}' needs a username and a password"));
            }
            return self
                .send_once(method, url, accept, None, credentials, true, payload, content_type)
                .await;
        }
        let token = self
            .authorize(&challenge, credentials)
            .await?
            .ok_or_else(|| format!("'{url}' answered a challenge we do not understand: {challenge}"))?;
        self.remember_token(url, &token);
        let response = self
            .send_once(method, url, accept, Some(&token), credentials, false, payload, content_type)
            .await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(format!("'{url}' refused the credentials it was given"));
        }
        Ok(response)
    }

    /// One request, with whichever authorization the caller has.
    #[allow(clippy::too_many_arguments)]
    async fn send_once(
        &self,
        method: reqwest::Method,
        url: &str,
        accept: Option<&str>,
        bearer: Option<&str>,
        credentials: Option<&RegistryCredentials>,
        basic: bool,
        payload: Payload<'_>,
        content_type: Option<&str>,
    ) -> Result<reqwest::Response, String> {
        let mut request = self.client.request(method, url);
        if let Some(accept) = accept {
            request = request.header(reqwest::header::ACCEPT, accept);
        }
        if let Some(content_type) = content_type {
            request = request.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        } else if basic {
            if let Some(credentials) = credentials {
                request = request.basic_auth(&credentials.username, Some(&credentials.password));
            }
        }
        if let Some(body) = payload.body()? {
            request = request.body(body);
        }
        request.send().await.map_err(|err| format!("cannot reach '{url}': {err}"))
    }

    /// Answer a `Bearer` challenge with a token from its realm.
    ///
    /// This is the standard registry flow (`WWW-Authenticate: Bearer realm=…,service=…,scope=…` → a GET
    /// of the realm → `{"token": …}`), and it is what makes a public pull from Docker Hub work at all:
    /// even anonymous pulls need a token there.
    async fn authorize(
        &self,
        challenge: &str,
        credentials: Option<&RegistryCredentials>,
    ) -> Result<Option<String>, String> {
        let parameters = challenge_parameters(challenge);
        let Some(realm) = parameters.get("realm") else {
            return Ok(None);
        };
        // The query string is built by hand because the client is compiled without the `query`
        // feature: a token realm takes `service` and `scope`, whose values carry `/` and `:`.
        let mut url = realm.to_string();
        let mut separator = if url.contains('?') { '&' } else { '?' };
        for key in ["service", "scope"] {
            if let Some(value) = parameters.get(key) {
                url.push(separator);
                url.push_str(key);
                url.push('=');
                url.push_str(&encode_query(value));
                separator = '&';
            }
        }
        let mut request = self.client.get(&url);
        if let Some(credentials) = credentials {
            request = request.basic_auth(&credentials.username, Some(&credentials.password));
        }
        let response = request.send().await.map_err(|err| format!("cannot reach the token service '{realm}': {err}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_sentence(realm, status));
        }
        #[derive(Deserialize)]
        struct Token {
            #[serde(default)]
            token: Option<String>,
            #[serde(default)]
            access_token: Option<String>,
        }
        let token: Token = response
            .json()
            .await
            .map_err(|err| format!("the token service '{realm}' answered something that is not a token: {err}"))?;
        Ok(token.token.or(token.access_token))
    }

    /// The token a previous challenge for this host produced, if any.
    fn cached_token(&self, url: &str) -> Option<String> {
        let host = host_of(url)?;
        self.tokens.lock().expect("the token cache").get(host).cloned()
    }

    /// Remember a token for its host.
    fn remember_token(&self, url: &str, token: &str) {
        if let Some(host) = host_of(url) {
            self.tokens.lock().expect("the token cache").insert(host.to_string(), token.to_string());
        }
    }
}

/// The host of a URL, which is what a token is cached by.
fn host_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    Some(rest.split('/').next().unwrap_or(rest))
}

/// The parameters of a `WWW-Authenticate` challenge (`realm="…",service="…",scope="…"`).
fn challenge_parameters(challenge: &str) -> HashMap<String, String> {
    let mut parameters = HashMap::new();
    let rest = challenge.split_once(' ').map(|(_, rest)| rest).unwrap_or(challenge);
    for part in rest.split(',') {
        if let Some((key, value)) = part.split_once('=') {
            parameters.insert(key.trim().to_ascii_lowercase(), value.trim().trim_matches('"').to_string());
        }
    }
    parameters
}

/// Percent-encode a query value (RFC 3986's unreserved set passes through, everything else escapes).
fn encode_query(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// The sentence a failed request gets: what was asked, and what came back.
fn status_sentence(url: &str, status: reqwest::StatusCode) -> String {
    match status {
        reqwest::StatusCode::NOT_FOUND => format!("'{url}' is not in the registry (404)"),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            format!("the registry refused '{url}' ({status}); it needs credentials this deployment has not given it")
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => format!("the registry is rate-limiting '{url}' (429); try again later"),
        _ => format!("'{url}' answered {status}"),
    }
}

/// The host a reference's API lives on — the host a **credential** is looked up by, which is why it is
/// public: `docker.io` is reached at `registry-1.docker.io`, and an operator's entry for the former has
/// to be found for the latter.
pub fn api_host(reference: &ImageRef) -> String {
    match reference.registry() {
        None => DEFAULT_REGISTRY.to_string(),
        Some("docker.io") | Some("index.docker.io") => DEFAULT_REGISTRY.to_string(),
        Some(host) => host.to_string(),
    }
}

/// The URL a reference's requests are built from.
///
/// A real registry is HTTPS. A **loopback** host is the one exception, and it is deliberate: a registry
/// run on the same machine for a deployment or a test has no certificate anyone can verify, which is
/// exactly the rule the container ecosystem already applies to `localhost`.
/// What a request carries, kept as a **description** rather than a `reqwest::Body`: a body is a stream,
/// a challenge retry has to send it again, and a stream cannot be cloned. A file body is streamed from
/// disk (the layer's own file), not read into memory.
#[derive(Clone, Copy)]
enum Payload<'a> {
    /// No body.
    Nothing,
    /// Bytes that are already in memory: a manifest whole, or one chunk of a layer.
    Bytes(&'a [u8]),
}

impl Payload<'_> {
    fn body(self) -> Result<Option<reqwest::Body>, String> {
        Ok(match self {
            Payload::Nothing => None,
            Payload::Bytes(bytes) => Some(reqwest::Body::from(bytes.to_vec())),
        })
    }
}

fn api_base(reference: &ImageRef) -> String {
    let host = api_host(reference);
    let scheme = if is_loopback(&host) { "http" } else { "https" };
    format!("{scheme}://{host}/v2/{}", reference.path())
}

/// The `<scheme>://<host>` an `/v2/…` base was built from — what a relative upload location hangs off.
fn api_root(base: &str) -> &str {
    base.split("/v2/").next().unwrap_or(base)
}

/// An upload location as an absolute URL: a registry may answer a **relative** one, and the upload
/// continues on the same host.
fn absolute_location(location: &str, base: &str) -> String {
    if location.starts_with("http") {
        location.to_string()
    } else {
        format!("{}/{}", api_root(base), location.trim_start_matches('/'))
    }
}

/// Whether a registry host is this machine.
fn is_loopback(host: &str) -> bool {
    let name = host.rsplit_once(':').map(|(name, _)| name).unwrap_or(host);
    name == "localhost" || name == "[::1]" || name.starts_with("127.") || name == "0.0.0.0"
}

/// One entry of a manifest or an index.
#[derive(Debug, Clone, Deserialize)]
struct Descriptor {
    digest: Digest,
    #[serde(default)]
    size: u64,
    #[serde(default, rename = "mediaType")]
    media_type: String,
    #[serde(default)]
    platform: Option<Platform>,
}

/// A manifest, an index, or neither — what the registry answered, read for what a pull needs.
#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    #[serde(default, rename = "mediaType")]
    media_type: Option<String>,
    #[serde(default)]
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Vec<Descriptor>,
    #[serde(default)]
    manifests: Vec<Descriptor>,
}

impl Manifest {
    /// Read a manifest body, using the registry's own media type when it sent one.
    fn parse(bytes: &[u8], media_type: &str) -> Result<Manifest, String> {
        let mut manifest: Manifest = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
        if !media_type.is_empty() {
            manifest.media_type = Some(media_type.to_string());
        }
        Ok(manifest)
    }

    /// Whether this is a list of manifests rather than an image.
    fn is_index(&self) -> bool {
        match &self.media_type {
            Some(media_type) => INDEX_TYPES.contains(&media_type.as_str()),
            // A registry that named no media type is read by its shape: a `manifests` array with
            // platforms in it is an index.
            None => !self.manifests.is_empty() && self.manifests.iter().any(|entry| entry.platform.is_some()),
        }
    }

    /// The entry for a platform, when the index has one.
    fn choose(&self, wanted: &Platform) -> Option<&Descriptor> {
        self.manifests
            .iter()
            .find(|entry| match &entry.platform {
                Some(platform) => platform.satisfies(wanted),
                None => false,
            })
    }

    /// Every platform the index offers, for a refusal that tells the operator what there is.
    fn platforms(&self) -> Vec<String> {
        self.manifests
            .iter()
            .filter_map(|entry| entry.platform.as_ref().map(Platform::key))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::ImageRef;
    use crate::scratch;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A scripted registry v2 API on loopback, with the images a test asks for.
    struct Fake {
        url: String,
        /// The images being served, so a test can change what a tag answers (a moved tag).
        images: Arc<std::sync::Mutex<Images>>,
        blob_hits: Arc<AtomicUsize>,
        token_hits: Arc<AtomicUsize>,
    }

    /// The fixture a registry serves: one config, two layers, a manifest per platform and an index.
    struct Images {
        config: Vec<u8>,
        layers: Vec<Vec<u8>>,
        /// (media type, body, digest) of the manifest for each platform.
        manifests: Vec<(String, Vec<u8>, Digest, Platform)>,
        index: Vec<u8>,
        index_digest: Digest,
    }

    const CONFIG_TYPE: &str = "application/vnd.oci.image.config.v1+json";
    const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
    const INDEX_TYPE: &str = "application/vnd.oci.image.index.v1+json";
    const LAYER_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

    fn build_images(platforms: &[Platform], declared_config_platform: Option<&Platform>) -> Images {
        build_images_with_marker(platforms, declared_config_platform, "")
    }

    /// The same fixture with a marker in its label, which changes every digest it builds — what a test
    /// needs to serve *different* bytes under one tag.
    fn build_images_with_marker(platforms: &[Platform], declared_config_platform: Option<&Platform>, marker: &str) -> Images {
        let declared = declared_config_platform.cloned().unwrap_or_else(Platform::host);
        let title = if marker.is_empty() { "Fake".to_string() } else { format!("Fake {marker}") };
        let config = serde_json::json!({
            "architecture": declared.architecture,
            "os": declared.os,
            "config": {
                "Entrypoint": ["/bin/sh"],
                "Cmd": ["-c", "echo ok"],
                "Env": ["PATH=/usr/bin"],
                "WorkingDir": "/app",
                "User": "1000",
                "ExposedPorts": {"8080/tcp": {}},
                "Labels": {"org.opencontainers.image.title": title}
            }
        })
        .to_string()
        .into_bytes();
        let config_digest = Digest::of_bytes(&config);
        let layers = vec![b"the first layer".to_vec(), b"the second layer".to_vec()];
        let layer_json: Vec<serde_json::Value> = layers
            .iter()
            .map(|bytes| {
                serde_json::json!({
                    "mediaType": LAYER_TYPE,
                    "digest": Digest::of_bytes(bytes).to_string(),
                    "size": bytes.len(),
                })
            })
            .collect();
        let mut manifests = Vec::new();
        for platform in platforms {
            let body = serde_json::json!({
                "schemaVersion": 2,
                "mediaType": MANIFEST_TYPE,
                "config": {
                    "mediaType": CONFIG_TYPE,
                    "digest": config_digest.to_string(),
                    "size": config.len(),
                },
                "layers": layer_json,
            })
            .to_string()
            .into_bytes();
            let digest = Digest::of_bytes(&body);
            manifests.push((MANIFEST_TYPE.to_string(), body, digest, platform.clone()));
        }
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": INDEX_TYPE,
            "manifests": manifests
                .iter()
                .map(|(media_type, _, digest, platform)| serde_json::json!({
                    "mediaType": media_type,
                    "digest": digest.to_string(),
                    "size": 100,
                    "platform": {
                        "os": platform.os,
                        "architecture": platform.architecture,
                        "variant": platform.variant,
                    },
                }))
                .collect::<Vec<_>>(),
        })
        .to_string()
        .into_bytes();
        let index_digest = Digest::of_bytes(&index);
        Images { config, layers, manifests, index, index_digest }
    }

    /// Start the scripted registry. `index` decides whether `latest` answers an index or a single
    /// manifest; `require_token` makes it ask for a Bearer token first; `corrupt_layer` serves layer
    /// bytes that do not match the digest the manifest declares; `lie_about_manifest` sends a
    /// `Docker-Content-Digest` that disagrees with the body.
    async fn serve(
        images: Images,
        index: bool,
        require_token: bool,
        corrupt_layer: bool,
        lie_about_manifest: bool,
    ) -> Fake {
        use axum::body::Body;
        use axum::extract::{Path, State};
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::{IntoResponse, Response};
        use axum::routing::get;
        use axum::Router;

        #[derive(Clone)]
        struct Shared {
            images: Arc<std::sync::Mutex<Images>>,
            index: bool,
            require_token: bool,
            corrupt_layer: bool,
            lie_about_manifest: bool,
            blob_hits: Arc<AtomicUsize>,
            token_hits: Arc<AtomicUsize>,
        }

        /// Refuse a request that carried no token, when the registry asks for one.
        fn unauthorized(port: u16) -> Response {
            (
                StatusCode::UNAUTHORIZED,
                [(
                    "www-authenticate",
                    format!(
                        "Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"fake\",scope=\"repository:library/app:pull\""
                    ),
                )],
                Body::empty(),
            )
                .into_response()
        }

        async fn manifest_by_reference(
            State(shared): State<Shared>,
            headers: HeaderMap,
            Path(reference): Path<String>,
        ) -> Response {
            if shared.require_token && !carries_a_token(&headers) {
                let port = port_of(&headers);
                return unauthorized(port);
            }
            let (index, lie) = (shared.index, shared.lie_about_manifest);
            let (media_type, body, digest) = {
                let images = shared.images.lock().expect("the fixture");
                let by_digest = images
                    .manifests
                    .iter()
                    .find(|(_, _, digest, _)| digest.to_string() == reference)
                    .map(|(media_type, body, digest, _)| (media_type.clone(), body.clone(), digest.clone()));
                match by_digest {
                    Some(manifest) => manifest,
                    None if index => (INDEX_TYPE.to_string(), images.index.clone(), images.index_digest.clone()),
                    None => match images.manifests.first() {
                        Some((media_type, body, digest, _)) => (media_type.clone(), body.clone(), digest.clone()),
                        None => return (StatusCode::NOT_FOUND, "no manifests").into_response(),
                    },
                }
            };
            let mut response = Response::new(Body::from(body));
            response.headers_mut().insert("content-type", media_type.parse().expect("a header"));
            let claimed = if lie { Digest::of_bytes(b"not the body") } else { digest };
            response
                .headers_mut()
                .insert("docker-content-digest", claimed.to_string().parse().expect("a header"));
            response
        }

        async fn blob(State(shared): State<Shared>, headers: HeaderMap, Path(digest): Path<String>) -> Response {
            if shared.require_token && !carries_a_token(&headers) {
                let port = port_of(&headers);
                return unauthorized(port);
            }
            shared.blob_hits.fetch_add(1, Ordering::SeqCst);
            let Ok(wanted) = Digest::parse(&digest) else {
                return (StatusCode::BAD_REQUEST, "not a digest").into_response();
            };
            let (config, layer) = {
                let images = shared.images.lock().expect("the fixture");
                let layer = images
                    .layers
                    .iter()
                    .position(|bytes| Digest::of_bytes(bytes) == wanted)
                    .map(|index| (index, images.layers[index].clone()));
                (Digest::of_bytes(&images.config) == wanted, layer)
            };
            if config {
                let images = shared.images.lock().expect("the fixture");
                return Response::new(Body::from(images.config.clone()));
            }
            match layer {
                Some((index, bytes)) => {
                    let bytes = if shared.corrupt_layer && index == 0 {
                        b"not the layer the manifest declares".to_vec()
                    } else {
                        bytes
                    };
                    Response::new(Body::from(bytes))
                }
                None => (StatusCode::NOT_FOUND, "no such blob").into_response(),
            }
        }

        /// Whether a request carried the token the fixture issues.
        fn carries_a_token(headers: &HeaderMap) -> bool {
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(|value| value == "Bearer let-me-in")
                .unwrap_or(false)
        }

        /// The port this server is on, from the request's own `Host` header.
        fn port_of(headers: &HeaderMap) -> u16 {
            headers
                .get("host")
                .and_then(|value| value.to_str().ok())
                .and_then(|host| host.rsplit_once(':').map(|(_, port)| port.to_string()))
                .and_then(|port| port.parse().ok())
                .unwrap_or(0)
        }

        async fn token(State(shared): State<Shared>, headers: HeaderMap) -> Response {
            shared.token_hits.fetch_add(1, Ordering::SeqCst);
            // The fixture's token service wants a username and a password, so "the deployment gave it
            // no credentials" is a case a test can reach (a real registry may well grant anonymous
            // tokens, which is the same code path with a 200).
            let basic = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(|value| value.starts_with("Basic "))
                .unwrap_or(false);
            if !basic {
                return (StatusCode::UNAUTHORIZED, "credentials required").into_response();
            }
            axum::Json(serde_json::json!({ "token": "let-me-in" })).into_response()
        }

        let blob_hits = Arc::new(AtomicUsize::new(0));
        let token_hits = Arc::new(AtomicUsize::new(0));
        let images = Arc::new(std::sync::Mutex::new(images));
        let shared = Shared {
            images: images.clone(),
            index,
            require_token,
            corrupt_layer,
            lie_about_manifest,
            blob_hits: blob_hits.clone(),
            token_hits: token_hits.clone(),
        };
        let app = Router::new()
            .route("/v2/", get(|| async { "{}" }))
            .route("/v2/library/app/manifests/{reference}", get(manifest_by_reference))
            .route("/v2/library/app/blobs/{digest}", get(blob))
            .route("/token", get(token))
            .with_state(shared);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let addr = listener.local_addr().expect("an address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Fake { url: format!("127.0.0.1:{}/library/app", addr.port()), images, blob_hits, token_hits }
    }

    fn a_reference(fake: &Fake, tag: &str) -> ImageRef {
        ImageRef::parse(&format!("{}:{tag}", fake.url)).expect("a reference")
    }

    #[tokio::test]
    async fn a_pull_stores_every_layer_and_writes_one_image_document() {
        let images = build_images(&[Platform::host()], None);
        let layer_digests: Vec<Digest> = images.layers.iter().map(|bytes| Digest::of_bytes(bytes)).collect();
        let config_digest = Digest::of_bytes(&images.config);
        let fake = serve(images, false, false, false, false).await;
        let root = scratch("registry-pull");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");

        let report = client
            .pull(&store, &a_reference(&fake, "latest"), &Platform::host(), None)
            .await
            .expect("the pull");
        assert_eq!(report.stored_blobs, 2);
        assert_eq!(report.reused_blobs, 0);
        assert_eq!(report.moved_from, None);
        assert_eq!(report.document.config, config_digest);
        assert_eq!(report.document.layers.iter().map(|layer| layer.digest.clone()).collect::<Vec<_>>(), layer_digests);
        assert_eq!(report.document.config_body.entrypoint, vec!["/bin/sh"]);
        assert_eq!(report.document.config_body.workdir.as_deref(), Some("/app"));
        assert_eq!(report.document.config_body.exposed_ports, vec!["8080/tcp"]);
        assert_eq!(report.document.display_name(), "Fake");
        assert_eq!(report.document.source_registry, fake.url.split('/').next().expect("a host"), "the registry host, port included");
        assert_eq!(report.document.refs, vec![a_reference(&fake, "latest")]);
        assert_eq!(report.document.size, report.document.layers.iter().map(|layer| layer.size).sum::<u64>());

        // The store holds the image and every byte it names, verified.
        assert!(store.has_image(&report.document.id));
        assert_eq!(store.get_image(&report.document.id).expect("the image"), report.document);
        for digest in report.document.blobs() {
            store.verify_blob(digest).expect("every blob verifies");
        }
        assert_eq!(store.resolve_reference(&a_reference(&fake, "latest")).expect("resolve"), Some(report.document.id));
        assert_eq!(store.list_images().expect("the catalogue").len(), 1);
    }

    #[tokio::test]
    async fn an_index_is_resolved_to_the_platform_this_host_runs() {
        // The index offers this host's platform and another one; the pull must take ours, and the
        // manifest it takes must be the one for that platform.
        let other = if Platform::host().architecture == "amd64" {
            Platform { os: "linux".into(), architecture: "arm64".into(), variant: None }
        } else {
            Platform { os: "linux".into(), architecture: "amd64".into(), variant: None }
        };
        let images = build_images(&[other.clone(), Platform::host()], None);
        let wanted = images
            .manifests
            .iter()
            .find(|(_, _, _, platform)| *platform == Platform::host())
            .expect("the host's manifest")
            .2
            .clone();
        let fake = serve(images, true, false, false, false).await;
        let root = scratch("registry-index");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");

        let report = client
            .pull(&store, &a_reference(&fake, "latest"), &Platform::host(), None)
            .await
            .expect("the pull");
        assert_eq!(report.document.id, wanted, "the manifest for this host's platform was taken");
        assert_eq!(report.document.platform, Platform::host());
        assert_ne!(report.document.id, Digest::of_bytes(b"not the body"));
    }

    #[tokio::test]
    async fn an_image_with_no_manifest_for_this_platform_is_refused_by_name() {
        let other = if Platform::host().architecture == "amd64" {
            Platform { os: "linux".into(), architecture: "arm64".into(), variant: None }
        } else {
            Platform { os: "linux".into(), architecture: "amd64".into(), variant: None }
        };
        let images = build_images(&[other.clone()], None);
        let fake = serve(images, true, false, false, false).await;
        let root = scratch("registry-platform");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");

        let refused = client
            .pull(&store, &a_reference(&fake, "latest"), &Platform::host(), None)
            .await
            .expect_err("no manifest for this platform");
        assert!(refused.contains(&Platform::host().key()), "{refused}");
        assert!(refused.contains(&other.key()), "the refusal says what there is: {refused}");
        assert_eq!(store.list_images().expect("the catalogue"), Vec::new());
        assert_eq!(fake.blob_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_layer_that_does_not_match_its_digest_is_refused_and_no_image_is_committed() {
        let images = build_images(&[Platform::host()], None);
        let fake = serve(images, false, false, true, false).await;
        let root = scratch("registry-corrupt");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");

        let refused = client
            .pull(&store, &a_reference(&fake, "latest"), &Platform::host(), None)
            .await
            .expect_err("the layer is not what the manifest declared");
        assert!(refused.contains("does not match the digest the manifest declares"), "{refused}");
        // Nothing is in the catalogue, and the bytes that did arrive are collectable garbage rather
        // than an image anybody could run.
        assert_eq!(store.list_images().expect("the catalogue"), Vec::new());
        // What did arrive — the configuration blob, and the layer stored under the digest its wrong
        // bytes actually have — is unreferenced, so collection reclaims every byte of it.
        assert!(store.garbage_collect().expect("collection").len() >= 1);
        assert_eq!(store.blob_bytes().expect("the bytes"), 0);
    }

    #[tokio::test]
    async fn a_manifest_whose_digest_header_disagrees_with_its_bytes_is_refused() {
        let images = build_images(&[Platform::host()], None);
        let fake = serve(images, false, false, false, true).await;
        let root = scratch("registry-lying-manifest");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");

        let refused = client
            .pull(&store, &a_reference(&fake, "latest"), &Platform::host(), None)
            .await
            .expect_err("the header is a claim, not the truth");
        assert!(refused.contains("says the manifest is"), "{refused}");
        assert_eq!(store.list_images().expect("the catalogue"), Vec::new());
    }

    #[tokio::test]
    async fn a_registry_that_asks_for_a_token_is_answered_and_the_pull_continues() {
        let images = build_images(&[Platform::host()], None);
        let fake = serve(images, false, true, false, false).await;
        let root = scratch("registry-token");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");
        let credentials = RegistryCredentials { username: "operator".into(), password: "secret".into() };

        // Even an anonymous pull needs the token flow; with credentials it is the same flow plus Basic
        // auth on the token request.
        let report = client
            .pull(&store, &a_reference(&fake, "latest"), &Platform::host(), Some(&credentials))
            .await
            .expect("the pull");
        assert!(store.has_image(&report.document.id));
        assert!(fake.token_hits.load(Ordering::SeqCst) >= 1, "the token service was asked");
        // The token is cached per host, so the layers did not ask for another one each.
        assert!(fake.token_hits.load(Ordering::SeqCst) <= 3, "the token is reused: {}", fake.token_hits.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_registry_that_needs_credentials_and_gets_none_says_so() {
        let images = build_images(&[Platform::host()], None);
        let fake = serve(images, false, true, false, false).await;
        let root = scratch("registry-nobody");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");

        // The token flow is tried without credentials (anonymous tokens are normal), and the registry
        // then refuses the pull: the sentence must say the deployment has not given it credentials.
        let refused = client
            .pull(&store, &a_reference(&fake, "latest"), &Platform::host(), None)
            .await
            .expect_err("the pull cannot be authorized");
        assert!(refused.contains("needs credentials this deployment has not given it") || refused.contains("refused"), "{refused}");
        assert_eq!(store.list_images().expect("the catalogue"), Vec::new());
    }

    #[tokio::test]
    async fn a_second_pull_of_the_same_image_downloads_no_layer_again() {
        let images = build_images(&[Platform::host()], None);
        let fake = serve(images, false, false, false, false).await;
        let root = scratch("registry-repull");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");
        let reference = a_reference(&fake, "latest");

        let first = client.pull(&store, &reference, &Platform::host(), None).await.expect("the first pull");
        assert_eq!(first.stored_blobs, 2);
        let after_first = fake.blob_hits.load(Ordering::SeqCst);
        let second = client.pull(&store, &reference, &Platform::host(), None).await.expect("the second pull");
        assert_eq!(second.document.id, first.document.id, "the same bytes are the same image");
        assert_eq!(second.stored_blobs, 0, "no layer was downloaded again");
        assert_eq!(second.reused_blobs, 2);
        // Only the config blob is fetched again (the layers were skipped by digest, before any request).
        assert_eq!(fake.blob_hits.load(Ordering::SeqCst) - after_first, 1);
        assert_eq!(store.list_images().expect("the catalogue").len(), 1, "one image, not two");
    }

    #[tokio::test]
    async fn a_pull_that_moves_a_tag_reports_the_image_it_moved_from() {
        let images = build_images(&[Platform::host()], None);
        let first_digest = images.manifests[0].2.clone();
        let fake = serve(images, false, false, false, false).await;
        let root = scratch("registry-move");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");
        let reference = a_reference(&fake, "latest");
        let first = client.pull(&store, &reference, &Platform::host(), None).await.expect("the first pull");
        assert_eq!(first.document.id, first_digest);
        assert_eq!(first.moved_from, None);

        // The registry now answers the same tag with a different manifest — an image was pushed over
        // it. The pull follows the tag, and reports which image lost it.
        let moved = build_images_with_marker(&[Platform::host()], None, "v2");
        *fake.images.lock().expect("the fixture") = moved;
        let second = client.pull(&store, &reference, &Platform::host(), None).await.expect("the second pull");
        assert_ne!(second.document.id, first_digest, "the tag points at different bytes now");
        assert_eq!(second.moved_from, Some(first_digest), "the pull reports the image the tag left");
        assert_eq!(store.resolve_reference(&reference).expect("resolve"), Some(second.document.id));
        assert!(!store.get_image(&first.document.id).expect("the first image").has_ref(&reference));
        assert_eq!(store.list_images().expect("the catalogue").len(), 2, "the image the tag left stays in the store");
    }

    #[tokio::test]
    async fn a_registry_that_answers_404_names_the_reference_and_the_status() {
        let images = build_images(&[Platform::host()], None);
        let fake = serve(images, false, false, false, false).await;
        let root = scratch("registry-404");
        let store = ImageStore::new(&root);
        let client = RegistryClient::new().expect("a client");

        // A repository the scripted registry does not serve: the reference and the status are in the
        // sentence, so an operator knows whether they typed it wrong or the registry is broken.
        let host = fake.url.rsplit_once('/').expect("a path").0;
        let missing = ImageRef::parse(&format!("{host}/nothing/here:latest")).expect("a reference");
        let refused = client.pull(&store, &missing, &Platform::host(), None).await.expect_err("there is no such image");
        assert!(refused.contains("nothing/here"), "{refused}");
        assert!(refused.contains("404"), "{refused}");
        assert_eq!(store.list_images().expect("the catalogue"), Vec::new());

        // A registry that is not listening at all is a different sentence again.
        let unreachable = ImageRef::parse("127.0.0.1:9/nothing/here:latest").expect("a reference");
        let refused = client.pull(&store, &unreachable, &Platform::host(), None).await.expect_err("it cannot be reached");
        assert!(refused.contains("cannot reach"), "{refused}");
    }

    #[test]
    fn the_registry_host_and_scheme_follow_the_reference() {
        let hub = ImageRef::parse("alpine:3.20").expect("a reference");
        assert_eq!(api_host(&hub), DEFAULT_REGISTRY);
        assert_eq!(api_base(&hub), "https://registry-1.docker.io/v2/library/alpine");
        let ghcr = ImageRef::parse("ghcr.io/owner/app:v1").expect("a reference");
        assert_eq!(api_base(&ghcr), "https://ghcr.io/v2/owner/app");
        // A loopback registry is plain HTTP: nobody can give it a certificate worth verifying.
        let local = ImageRef::parse("127.0.0.1:5000/team/app:dev").expect("a reference");
        assert_eq!(api_base(&local), "http://127.0.0.1:5000/v2/team/app");
        let localhost = ImageRef::parse("localhost:5000/app:dev").expect("a reference");
        // `library/` is Docker Hub's convention for a bare name; another registry has no such path.
        assert_eq!(api_base(&localhost), "http://localhost:5000/v2/app");
        assert!(is_loopback("127.0.0.1:5000"));
        assert!(is_loopback("[::1]:5000"));
        assert!(!is_loopback("registry.example.com"));
    }

    #[test]
    fn a_bearer_challenge_is_read_into_its_parameters() {
        let parameters = challenge_parameters(
            "Bearer realm=\"https://auth.docker.io/token\",service=\"registry.docker.io\",scope=\"repository:library/alpine:pull\"",
        );
        assert_eq!(parameters.get("realm").map(String::as_str), Some("https://auth.docker.io/token"));
        assert_eq!(parameters.get("service").map(String::as_str), Some("registry.docker.io"));
        assert_eq!(parameters.get("scope").map(String::as_str), Some("repository:library/alpine:pull"));
        assert!(challenge_parameters("Basic realm=\"registry\"").get("realm").is_some());
    }
    /// A registry that **accepts** uploads, as a plain TCP server: the push flow is the one thing the
    /// pull fixture cannot exercise, and this needs no second web framework to serve five routes.
    struct PushRegistry {
        port: u16,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    fn a_push_registry(have: Vec<Digest>) -> PushRegistry {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = listener.local_addr().expect("the address").port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().expect("the stream"));
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    let done = line == "\r\n" || line == "\n";
                    head.push_str(&line);
                    if done {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                if length > 0 {
                    reader.read_exact(&mut body).expect("the body");
                }
                let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let target = parts.next().unwrap_or_default().to_string();
                recorder.lock().expect("the recorder").push(format!("{method} {target}"));
                let (status, location) = if method == "HEAD" {
                    let known = have.iter().any(|digest| target.ends_with(&digest.to_string()));
                    (if known { "200 OK" } else { "404 Not Found" }, None)
                } else if method == "POST" {
                    ("202 Accepted", Some("/v2/library/app/blobs/uploads/one"))
                } else if method == "PATCH" {
                    ("202 Accepted", Some("/v2/library/app/blobs/uploads/one"))
                } else if method == "PUT" && target.contains("/blobs/uploads/") {
                    ("201 Created", None)
                } else if method == "PUT" {
                    ("201 Created", None)
                } else {
                    ("405 Method Not Allowed", None)
                };
                let mut answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n");
                if let Some(location) = location {
                    answer.push_str(&format!("location: {location}\r\n"));
                }
                answer.push_str("\r\n");
                let _ = stream.write_all(answer.as_bytes());
                let _ = stream.flush();
            }
        });
        PushRegistry { port, seen }
    }

    /// §13.9: a non-empty `registries.yml` is the operator's declaration of **which** registries this
    /// deployment talks to, so an air-gapped deployment refuses everything else — and the refusal happens
    /// **before a socket is opened**, which is what makes the gate worth having.
    #[tokio::test]
    async fn a_registry_the_operator_did_not_declare_is_refused_before_anything_is_sent() {
        let root = crate::scratch("registry-gate");
        let store = ImageStore::new(root.join("container-images"));
        let registry = a_push_registry(Vec::new());
        let document = a_store_image(&store);
        let reference = ImageRef::parse(&format!("127.0.0.1:{}/library/app:1", registry.port)).expect("a reference");

        // Declared: some other registry. The one this push is for is not covered by it.
        let mut list = crate::registries::RegistryList::default();
        list.upsert(crate::registries::Registry { name: "ghcr.io".to_string(), ..Default::default() })
            .expect("an entry");
        list.save(&store.root().join("registries.yml")).expect("the list");

        let client = RegistryClient::new().expect("the client");
        let refused = client.push(&store, &document, &reference, None).await.expect_err("undeclared");
        assert!(refused.contains(&format!("127.0.0.1:{}", registry.port)), "{refused}");
        assert!(refused.contains("registries.yml"), "the sentence names the file that would allow it: {refused}");
        assert!(registry.seen.lock().expect("the recorder").is_empty(), "not one request was sent: {:?}", registry.seen.lock());

        // And the same for a pull: the gate is in the client, so every door has it.
        let refused = client
            .pull(&store, &reference, &Platform::host(), None)
            .await
            .expect_err("undeclared");
        assert!(refused.contains("registries.yml"), "{refused}");
        assert!(registry.seen.lock().expect("the recorder").is_empty(), "still nothing sent");

        // Declaring the host it is really reached at allows it, which is what an operator fixing an
        // air-gapped deployment does.
        list.upsert(
            crate::registries::Registry { name: format!("127.0.0.1:{}", registry.port), ..Default::default() },
        )
        .expect("an entry");
        list.save(&store.root().join("registries.yml")).expect("the list");
        client.push(&store, &document, &reference, None).await.expect("the declared registry");
        assert!(!registry.seen.lock().expect("the recorder").is_empty(), "and now the push is sent");
    }

    /// `docker push`: every blob is `HEAD`ed first, uploaded when the registry lacks it, and the manifest
    /// goes last — the step that makes the image exist under the tag. The manifest is the store's own
    /// bytes, so what the registry receives is the image the harness holds, digest and all.
    #[tokio::test]
    async fn a_push_uploads_only_what_the_registry_lacks_and_writes_the_manifest_last() {
        let root = crate::scratch("push");
        let store = ImageStore::new(root.join("container-images"));
        let registry = a_push_registry(Vec::new());
        let reference = ImageRef::parse(&format!("127.0.0.1:{}/library/app:1", registry.port)).expect("a reference");
        let document = a_store_image(&store);

        let client = RegistryClient::new().expect("the client");
        let report = client.push(&store, &document, &reference, None).await.expect("the push");
        assert_eq!(report.blobs_uploaded, 2, "the configuration and the layer: {report:?}");
        assert_eq!(report.blobs_reused, 0);
        assert_eq!(report.digest, document.id, "the manifest pushed is the one the store holds");

        let seen = registry.seen.lock().expect("the recorder").clone();
        let head_count = seen.iter().filter(|line| line.starts_with("HEAD ")).count();
        assert_eq!(head_count, 2, "each blob is checked before it is sent: {seen:?}");
        assert!(seen.iter().any(|line| line.starts_with("POST /v2/library/app/blobs/uploads/")), "{seen:?}");
        assert!(seen.iter().any(|line| line.starts_with("PATCH /v2/library/app/blobs/uploads/one")), "{seen:?}");
        let finished: Vec<&String> = seen.iter().filter(|line| line.starts_with("PUT /v2/library/app/blobs/uploads/one?digest=")).collect();
        assert_eq!(finished.len(), 2, "one close per blob: {seen:?}");
        let manifest_put = seen.iter().position(|line| line.starts_with("PUT /v2/library/app/manifests/1")).expect("the manifest PUT");
        let first_upload = seen.iter().position(|line| line.starts_with("POST ")).expect("an upload");
        assert!(manifest_put > first_upload, "the manifest goes last: {seen:?}");

        // A registry that already has both blobs is sent only the manifest.
        let second = a_push_registry(vec![document.config.clone(), document.layers[0].digest.clone()]);
        let reference = ImageRef::parse(&format!("127.0.0.1:{}/library/app:2", second.port)).expect("a reference");
        let report = client.push(&store, &document, &reference, None).await.expect("the second push");
        assert_eq!((report.blobs_uploaded, report.blobs_reused), (0, 2), "{report:?}");
        let seen = second.seen.lock().expect("the recorder").clone();
        assert!(!seen.iter().any(|line| line.starts_with("POST ")), "nothing is uploaded twice: {seen:?}");
        assert!(seen.iter().any(|line| line.starts_with("PUT /v2/library/app/manifests/2")), "{seen:?}");
    }

    /// An image in a store: a layer, a configuration, the manifest those two make, and a tag.
    fn a_store_image(store: &ImageStore) -> ImageDocument {
        let layer_tar = b"a layer, as bytes".to_vec();
        let layer_digest = store.put_blob_bytes(&layer_tar).expect("the layer");
        let config = serde_json::to_vec(&serde_json::json!({
            "architecture": crate::image::oci_architecture(),
            "os": "linux",
            "config": { "Cmd": ["/bin/sh"] },
            "rootfs": { "type": "layers", "diff_ids": [layer_digest.to_string()] },
        }))
        .expect("the configuration");
        let config_digest = store.put_blob_bytes(&config).expect("the configuration blob");
        let layers = vec![Layer {
            digest: layer_digest,
            size: layer_tar.len() as u64,
            media_type: crate::archive::OCI_LAYER_TAR.to_string(),
        }];
        let (id, manifest) = crate::archive::synthesise_manifest(&config_digest, config.len() as u64, &layers)
            .expect("the manifest");
        store.put_blob_bytes(&manifest).expect("the manifest blob");
        let document = ImageDocument::new(
            id,
            crate::archive::OCI_MANIFEST,
            Platform::host(),
            config_digest,
            parse_oci_config(&config).expect("the configuration parses").0,
            layers,
            "test",
        );
        store.put_image(&document).expect("the image");
        document
    }

}
