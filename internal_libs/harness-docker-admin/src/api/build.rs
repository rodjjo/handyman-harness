//! The Dockerfile engine behind `POST /build`, and BuildKit's refused session.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// The query `docker build` sends (the legacy builder, `DOCKER_BUILDKIT=0`).
#[derive(Debug, Deserialize)]
pub(crate) struct BuildQuery {
    #[serde(default)]
    dockerfile: Option<String>,
    /// The tags (`t=`). The client writes the key once per tag, and a **single** one arrives as a
    /// string rather than a one-element sequence, so both shapes are read.
    #[serde(rename = "t", default, deserialize_with = "one_or_many")]
    tags: Vec<String>,
    #[serde(default)]
    buildargs: Option<String>,
    #[serde(default)]
    q: Option<String>,
    /// Named by a multi-stage build; this engine builds one stage.
    #[serde(default)]
    target: Option<String>,
    /// `--platform`: only this host's is built.
    #[serde(default)]
    platform: Option<String>,
    /// `--pull`: this build never pulls a base image, so it is refused rather than ignored.
    #[serde(default)]
    pull: Option<String>,
    #[serde(default)]
    cachefrom: Option<String>,
    /// `--no-cache` (`nocache=1`): neither read the build cache nor write to it.
    #[serde(default)]
    nocache: Option<String>,
}

/// `POST /build` — the Dockerfile engine (`specs/feature-sandboxed-containers.md` §6.6, P5).
///
/// The body **is** the context, as a tar; it is spooled and extracted into a directory of its own under
/// the store's `incoming/` (which the start-up sweep clears), and the builder runs from there. The
/// answer is the classic JSON stream the client prints (`Step 1/4 : FROM …`, then the id), because that
/// is what `docker build` reads — and a refusal is this API's usual `{"message": …}`, which the client
/// prints verbatim.
pub(crate) async fn build(State(admin): State<Arc<Admin>>, headers: HeaderMap, Query(query): Query<BuildQuery>, body: Body) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Build) {
        return response;
    }
    // What this engine does not do is **refused by name** rather than ignored: a build that quietly
    // ignored `--pull` or a `--target` would produce an image nobody asked for.
    if let Some(target) = query.target.filter(|target| !target.is_empty()) {
        return bad_request(&format!(
            "this build builds **every stage** of a multi-stage Dockerfile, so '--target {target}' cannot be \
             honoured: the whole file is built and each stage is committed"
        ));
    }
    if let Some(platform) = query.platform.filter(|platform| !platform.is_empty()) {
        let host = harness_docker_images::Platform::host();
        if !platform.contains(&host.architecture) {
            return bad_request(&format!(
                "this build can only produce an image for the host it runs on ({}), not '{platform}'",
                host.key()
            ));
        }
    }
    if query.pull.as_deref().map(truthy).unwrap_or(false) {
        return bad_request(
            "`--pull` is not honoured: the harness never pulls behind the operator's back, so pull the base image \
             first (`docker pull`) and build from the store",
        );
    }
    // `--cache-from=a,b` (the CLI's spelling) names images whose recorded stages seed the cache; each is
    // read from the store, and one that is not there is said so rather than silently ignored.
    let cache_from = match query.cachefrom.as_deref().filter(|value| !value.trim().is_empty()) {
        Some(list) => match list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(harness_docker_images::ImageRef::parse)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(images) => images,
            Err(err) => return bad_request(&err),
        },
        None => Vec::new(),
    };
    let tags = match query
        .tags
        .iter()
        .filter(|tag| !tag.is_empty())
        .map(|tag| harness_docker_images::ImageRef::parse(tag))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(tags) => tags,
        Err(err) => return bad_request(&err),
    };
    let build_args = match harness_docker_build::dockerfile::build_args(query.buildargs.as_deref()) {
        Ok(args) => args,
        Err(err) => return bad_request(&err),
    };
    let dockerfile = query.dockerfile.unwrap_or_else(|| "Dockerfile".to_string());
    if dockerfile.starts_with('/') || dockerfile.split('/').any(|part| part == "..") {
        return bad_request(&format!("the Dockerfile '{dockerfile}' is not a path inside the build context"));
    }

    let store = admin.manager.store().clone();
    let scratch = store.incoming_dir().join(format!("build-{}", uuid::Uuid::new_v4()));
    let context = scratch.join("context");
    let spool = scratch.join("context.tar");
    if let Err(err) = fs::create_dir_all(&context) {
        return internal(&format!("cannot prepare the build: {err}"));
    }
    if let Err(err) = spool_body(body, &spool).await {
        let _ = fs::remove_dir_all(&scratch);
        return bad_request(&err);
    }
    let extracted = {
        let context = context.clone();
        tokio::task::spawn_blocking(move || {
            let file = fs::File::open(&spool).map_err(|err| format!("cannot read the build context: {err}"))?;
            harness_docker_images::archive::unpack_tar(file, &context)
        })
        .await
    };
    match extracted {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = fs::remove_dir_all(&scratch);
            return bad_request(&err);
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&scratch);
            return internal(&format!("the build context was not extracted: {err}"));
        }
    }

    let request = harness_docker_build::BuildRequest {
        context,
        dockerfile,
        tags,
        build_args,
        // `--no-cache` (`nocache=1`) neither reads the cache nor writes to it.
        no_cache: query.nocache.as_deref().map(truthy).unwrap_or(false),
        cache_from,
    };
    let manager = Arc::clone(&admin.manager);
    let reference = workspace.reference.clone();
    let built = tokio::task::spawn_blocking(move || harness_docker_build::build(&manager, &reference, &request)).await;
    let _ = fs::remove_dir_all(&scratch);

    match built {
        Ok(Ok(report)) => {
            // The classic client reads a stream of `{"stream": …}` lines; the last line carries the
            // facts a caller that is not the CLI wants (the image and the tags it wrote).
            let quiet = query.q.as_deref().map(truthy).unwrap_or(false);
            let mut lines: Vec<serde_json::Value> = Vec::new();
            if !quiet {
                lines.extend(report.steps.iter().map(|step| json!({ "stream": format!("{step}\n") })));
            }
            lines.push(json!({
                "status": "ok",
                "image": report.image.id.to_string(),
                "short": report.image.id.short(),
                "refs": report.refs.iter().map(|reference| reference.to_string()).collect::<Vec<_>>(),
                "layers": report.layers,
                // Only reached with the image in the store: the workspace that built it (an image
                // administrator — the policy above) may run it, named by its tag or by its digest when
                // the build gave it no tag.
                "note": admin.note_the_created_image(
                    &workspace,
                    &report
                        .refs
                        .first()
                        .map(|reference| reference.to_string())
                        .unwrap_or_else(|| report.image.id.to_string()),
                ),
            }));
            let body = lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n") + "\n";
            (StatusCode::OK, [("content-type", "application/json")], body).into_response()
        }
        // A build that failed is the caller's Dockerfile's fault (a bad instruction, a failing `RUN`, a
        // base image that is not there): a 400 with the builder's sentence, which the client prints.
        Ok(Err(err)) => bad_request(&err),
        Err(err) => internal(&format!("the build did not run: {err}")),
    }
}

/// `POST /grpc` — the **BuildKit gRPC API**, reached over the h2c hijack a `docker` client derives its
/// BuildKit client from (`specs/buildkit-support.md` §4.1/§4.4).
///
/// The two ends of that connection are the client's gRPC client and a real `buildkitd`'s gRPC server,
/// so the connection is proxied **byte for byte** to the workspace's own rootless daemon: every
/// BuildKit RPC (`ListWorkers`, `Info`, `Solve`, `Status`, `DiskUsage`, `Prune`, …) is served by
/// upstream BuildKit itself, at the version this deployment pinned. None of the protocol is
/// reimplemented here, and none needs to be — the daemon is the source of truth.
pub(crate) async fn buildkit_grpc(State(admin): State<Arc<Admin>>, request: axum::extract::Request) -> Response {
    let workspace = match admin.workspace_for(request.headers()) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Build) {
        return response;
    }
    // Before the upgrade: a hijacked connection to a daemon that is not there would be a dead socket,
    // and buildx's driver probe has to see a real refusal so it can fall back rather than 101-then-hang.
    let endpoint = match admin.ensure_buildkit(&workspace) {
        Ok(endpoint) => endpoint,
        Err(err) => return buildkit_unavailable(&err),
    };
    let (mut parts, _body) = request.into_parts();
    let upgrade = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();
    let Some(upgrade) = upgrade else {
        return bad_request(
            "the BuildKit API needs the connection upgrade the Docker client asks for (`Upgrade: h2c`)",
        );
    };
    let socket = endpoint.socket_path.clone();
    let store = admin.manager.store().clone();
    // The proxy stores the image a `moby` solve produced, and the workspace that built it may run it:
    // the handle and the workspace travel with the connection, so the allow happens where the import
    // does — after the image is really in the store (`buildkit_proxy::store_built_image`).
    let workspaces = Arc::clone(&admin.workspaces);
    let builder = workspace.clone();
    tokio::spawn(async move {
        let upgraded = match upgrade.await {
            Ok(upgraded) => upgraded,
            Err(err) => {
                harness_log::warn("harness-docker-admin", format!("the BuildKit connection never upgraded: {err}"));
                return;
            }
        };
        // HTTP/2 all the way: the client's gRPC client on one side, the daemon's gRPC server on the
        // other, with the `moby` exporter translated in between (`buildkit_proxy.rs`).
        if let Err(err) = super::buildkit_proxy::serve(upgraded, socket, store, workspaces, builder).await {
            harness_log::warn("harness-docker-admin", format!("the BuildKit connection ended: {err}"));
        }
    });
    switching_protocols("h2c")
}

/// `POST /session` — the client's session server (build context over filesync, registry auth, secrets),
/// carried into the workspace's `buildkitd` through its `Control.Session` stream
/// (`specs/buildkit-support.md` §4.1, `api/buildkit_session.rs`).
///
/// The direction here is the opposite of `/grpc`: the **client** runs the gRPC server and the daemon
/// dials into it, so this side is the one that opens `Control.Session` and pumps the bytes both ways.
pub(crate) async fn buildkit_session(State(admin): State<Arc<Admin>>, request: axum::extract::Request) -> Response {
    let workspace = match admin.workspace_for(request.headers()) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Build) {
        return response;
    }
    let endpoint = match admin.ensure_buildkit(&workspace) {
        Ok(endpoint) => endpoint,
        Err(err) => return buildkit_unavailable(&err),
    };
    // The session's identity travels in the request's own headers (`X-Docker-Expose-Session-Uuid`, the
    // shared key and one `…-Grpc-Method` per exposed service); forwarding them as gRPC metadata is what
    // makes `buildkitd` register the session under the id the client's `Solve` request will name.
    let metadata: Vec<(String, String)> = request
        .headers()
        .iter()
        .filter(|(name, _)| name.as_str().to_ascii_lowercase().starts_with("x-docker-expose-session"))
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_string(), value.to_string()))
        })
        .collect();
    let (mut parts, _body) = request.into_parts();
    let upgrade = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();
    let Some(upgrade) = upgrade else {
        return bad_request(
            "a BuildKit session needs the connection upgrade the Docker client asks for (`Upgrade: h2c`)",
        );
    };
    let socket = endpoint.socket_path.clone();
    tokio::spawn(async move {
        let upgraded = match upgrade.await {
            Ok(upgraded) => upgraded,
            Err(err) => {
                harness_log::warn("harness-docker-admin", format!("the BuildKit session connection never upgraded: {err}"));
                return;
            }
        };
        if let Err(err) = super::buildkit_session::bridge(socket, metadata, hyper_util::rt::TokioIo::new(upgraded)).await {
            harness_log::warn("harness-docker-admin", format!("the BuildKit session ended: {err}"));
        }
    });
    switching_protocols("h2c")
}

/// The `101` a hijack answers with, naming the protocol that was agreed.
fn switching_protocols(proto: &str) -> Response {
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", proto)
        .body(Body::empty())
        .unwrap_or_else(|err| internal(&format!("cannot answer the connection upgrade: {err}")))
}

/// A sentence where the BuildKit path could not be served: the client prints it, and buildx's driver
/// probe reads a non-`101` as "this daemon has no BuildKit to give me", which is what makes it fall
/// back rather than sit on a dead hijack.
fn buildkit_unavailable(sentence: &str) -> Response {
    not_implemented(sentence)
}


/// Spool a request body to `path`, a chunk at a time.
pub(crate) async fn spool_body(body: Body, path: &std::path::Path) -> Result<(), String> {
    use futures::StreamExt as _;
    use tokio::io::AsyncWriteExt as _;
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|err| format!("cannot write the archive to {}: {err}", path.display()))?;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| format!("the archive stopped arriving: {err}"))?;
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("cannot write the archive to {}: {err}", path.display()))?;
    }
    file.flush().await.map_err(|err| format!("cannot write the archive to {}: {err}", path.display()))?;
    Ok(())
}
