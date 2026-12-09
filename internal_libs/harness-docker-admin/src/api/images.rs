//! Image verbs: list, pull, push, tag, remove, load, save, history, search and commit, with the query/body structs and time helpers they read.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

pub(crate) async fn images(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::ListImages) {
        return response;
    }
    let resolution = match admin.resolution(&workspace) {
        Ok(resolution) => resolution,
        Err(response) => return response,
    };
    let images = match admin.manager.store().list_images() {
        Ok(images) => images,
        Err(err) => return internal(&err),
    };
    let listed: Vec<serde_json::Value> = images
        .into_iter()
        // **Filtered, not refused** (requirement 12): a workspace is answered the images it may use and
        // never learns that another image exists. The admin surface is not filtered — and neither is an
        // **image administrator**, which is managing the store rather than choosing from it (§7.4).
        .filter(|image| admin.surface == Surface::Admin || workspace.image_admin || resolution.allows(&image.id))
        .map(|image| {
            json!({
                "Id": image.id.to_string(),
                "RepoTags": image.refs.iter().map(ImageRef::to_string).collect::<Vec<_>>(),
                "Created": unix_seconds(&image.pulled_at),
                "Size": image.size,
                "Labels": image.config_body.labels,
            })
        })
        .collect();
    axum::Json(listed).into_response()
}

#[derive(Debug, Deserialize)]
pub(crate) struct PullQuery {
    #[serde(rename = "fromImage")]
    from_image: Option<String>,
    tag: Option<String>,
}

/// `POST /images/create?fromImage=alpine&tag=3.20` — a pull, for the surfaces the policy allows it on.
///
/// The pull itself is `harness-docker-images`' registry client: the same code the operator's admin
/// surface uses, so a workspace that is an image administrator gets exactly what the operator gets.
/// Credentials are the deployment's own environment for now (`registries.yml` and `${VAR}` references
/// are not wired yet), which means an anonymous pull — enough for Docker Hub's public images and
/// refused by the registry with its own sentence for anything else.
pub(crate) async fn pull(State(admin): State<Arc<Admin>>, headers: HeaderMap, Query(query): Query<PullQuery>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let Some(from) = query.from_image else {
        return bad_request("a pull needs `fromImage` (the repository to fetch)");
    };
    let reference = match &query.tag {
        Some(tag) if !tag.is_empty() && !tag.starts_with("sha256:") => format!("{from}:{tag}"),
        _ => from.clone(),
    };
    let reference = match ImageRef::parse(&reference) {
        Ok(reference) => reference,
        Err(err) => return bad_request(&err),
    };
    // The policy first: a workspace that is not an image administrator is refused before any network
    // work happens, and the sentence it gets is the one about the switch rather than about a registry.
    let action = Action::Pull { reference: reference.to_string() };
    if let Err(response) = admin.judge(&workspace, &action) {
        return response;
    }
    // buildx's **own** builder image: the `docker-container` driver pulls it before it ever asks the
    // daemon for a container, and this deployment can never run the builder it is for (see
    // `buildx_builder_sentence`). Refusing the download means a plain `docker build` fails fast with the
    // answer instead of pulling ~90 MB whose only use is a container this deployment never boots.
    if reference.repository() == "docker.io/moby/buildkit" && reference.tag() == "buildx-stable-1" {
        return not_implemented(&buildx_builder_sentence());
    }
    let client = match harness_docker_images::RegistryClient::new() {
        Ok(client) => client,
        Err(err) => return internal(&err),
    };
    let credentials = admin.manager.store().credentials_for(&reference);
    match client
        .pull(
            admin.manager.store(),
            &reference,
            &harness_docker_images::Platform::host(),
            credentials.as_ref(),
        )
        .await
    {
        Ok(report) => axum::Json(json!({
            "status": "ok",
            "image": report.document.id.to_string(),
            "reference": report.reference.to_string(),
            "stored_blobs": report.stored_blobs,
            "reused_blobs": report.reused_blobs,
            // The workspace that pulled it may run it — it is an image administrator, the policy above
            // said so — and this branch is only reached with the image **in the store**.
            "note": admin.note_the_created_image(&workspace, &reference.to_string()),
        }))
        .into_response(),
        Err(err) => conflict(&err),
    }
}

/// The query `docker push` sends: the tag, when the client named one.
#[derive(Debug, Deserialize)]
pub(crate) struct PushQuery {
    #[serde(default)]
    tag: Option<String>,
}

/// `POST /images/{name}/push` — `docker push`: the image's blobs and manifest to its registry.
///
/// `docker push` with a tag pushes that tag; without one it pushes **every** tag of the repository, which
/// is what `docker push repo` means, so both are served. The policy is the store's second switch
/// (`Action::Push`): a workspace may push only when the operator made it an image administrator.
/// `/images/{*rest}` — a name that is a **repository** (which has slashes) with the verb as the tail:
/// `/images/<name>`, `/images/<name>/push`, `/images/<name>/tag`, `/images/<name>/get`,
/// `/images/<name>/history`. Anything else keeps the fallback's by-name refusal.
pub(crate) async fn image_route(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(rest): Path<String>,
    method: axum::http::Method,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let (name, verb) = match rest.rsplit_once('/') {
        Some((name, verb)) if matches!(verb, "push" | "tag" | "get" | "history") => (name.to_string(), verb.to_string()),
        _ => (rest.clone(), String::new()),
    };
    if name.is_empty() {
        return not_implemented(&format!("the harness does not implement {method} /images/{rest}"));
    }
    match (method.clone(), verb.as_str()) {
        (axum::http::Method::POST, "push") => {
            push_named(admin, headers, name, PushQuery { tag: query.get("tag").cloned() }).await
        }
        (axum::http::Method::POST, "tag") => {
            tag_image(admin, headers, name, TagQuery { repo: query.get("repo").cloned(), tag: query.get("tag").cloned() })
                .await
        }
        (axum::http::Method::GET, "get") => save_image(admin, headers, name).await,
        (axum::http::Method::GET, "history") => history(admin, headers, name).await,
        (axum::http::Method::DELETE, "") => remove_image(admin, headers, name).await,
        _ => not_implemented(&format!("the harness does not implement {method} /images/{rest}")),
    }
}

pub(crate) async fn push_named(
    admin: Arc<Admin>,
    headers: HeaderMap,
    name: String,
    query: PushQuery,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let store = admin.manager.store().clone();
    // Which tags to push: the one named, or every tag the repository has here.
    let references: Vec<harness_docker_images::ImageRef> = match query.tag.as_deref().filter(|tag| !tag.is_empty()) {
        Some(tag) => match harness_docker_images::ImageRef::parse(&format!("{name}:{tag}")) {
            Ok(reference) => vec![reference],
            Err(err) => return bad_request(&err),
        },
        None => {
            let repository = match harness_docker_images::ImageRef::parse(&format!("{name}:latest")) {
                Ok(reference) => reference.repository().to_string(),
                Err(err) => return bad_request(&err),
            };
            let documents = match store.images_in_repository(&repository) {
                Ok(documents) => documents,
                Err(err) => return bad_request(&err),
            };
            let mut references: Vec<harness_docker_images::ImageRef> = documents
                .iter()
                .flat_map(|document| document.refs.iter().cloned())
                .filter(|reference| reference.repository() == repository)
                .collect();
            references.dedup();
            if references.is_empty() {
                return not_found(&format!("no image '{name}' is in the store with a tag to push"));
            }
            references
        }
    };
    let client = match harness_docker_images::RegistryClient::new() {
        Ok(client) => client,
        Err(err) => return internal(&err),
    };
    let mut pushed = Vec::new();
    for reference in &references {
        if let Err(response) = admin.judge(&workspace, &Action::Push { reference: reference.to_string() }) {
            return response;
        }
        let Some(digest) = (match store.resolve_reference(reference) {
            Ok(digest) => digest,
            Err(err) => return bad_request(&err),
        }) else {
            return not_found(&format!("no image '{reference}' is in the store to push"));
        };
        let document = match store.get_image(&digest) {
            Ok(document) => document,
            Err(err) => return not_found(&err),
        };
        let credentials = store.credentials_for(reference);
        match client.push(&store, &document, reference, credentials.as_ref()).await {
            Ok(report) => pushed.push(json!({
                "reference": report.reference.to_string(),
                "digest": report.digest.to_string(),
                "blobs_uploaded": report.blobs_uploaded,
                "blobs_reused": report.blobs_reused,
            })),
            Err(err) => return conflict(&err),
        }
    }
    axum::Json(json!({ "status": "ok", "pushed": pushed })).into_response()
}

/// `GET /images/search` — a registry's catalogue is not something this build asks anyone.
pub(crate) async fn search_images(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::SearchImages) {
        return response;
    }
    not_implemented(
        "searching a registry is not implemented yet in this build: pull a reference you already know, or look it up \
         on the registry's own site",
    )
}

/// `POST /images/load` — `docker load`: read an archive into the store (§6.6).
///
/// The body **is** the archive, and it is spooled to a file in the store's own `incoming/` directory
/// before it is read: a `docker save` archive is hundreds of megabytes, so buffering it in memory to
/// hand it to the store would be the one place this API needs memory proportional to the image. The
/// spool file is a plain file in the directory the store sweeps at start-up, and the import's own
/// staging directory is removed as soon as it finishes (or by that same sweep, if it is killed).
pub(crate) async fn load_image(State(admin): State<Arc<Admin>>, headers: HeaderMap, body: Body) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::LoadImage) {
        return response;
    }
    let store = admin.manager.store().clone();
    let spool = store.incoming_dir().join(format!("load-{}.tar", uuid::Uuid::new_v4()));
    if let Err(err) = fs::create_dir_all(store.incoming_dir()) {
        return internal(&format!("cannot prepare the import: {err}"));
    }
    if let Err(err) = spool_body(body, &spool).await {
        let _ = fs::remove_file(&spool);
        return bad_request(&err);
    }
    let imported = tokio::task::spawn_blocking({
        let spool = spool.clone();
        move || {
            let file = fs::File::open(&spool).map_err(|err| format!("cannot read the uploaded archive: {err}"))?;
            harness_docker_images::import_archive(&store, file)
        }
    })
    .await;
    let _ = fs::remove_file(&spool);

    match imported {
        Ok(Ok(report)) => {
            // `docker load` reads a **stream of JSON messages**, the way a pull does: the `stream` lines
            // are what it prints (`Loaded image: …`), and the last line carries the facts a caller that
            // is not the CLI wants.
            let mut lines = Vec::new();
            for image in &report.images {
                if image.refs.is_empty() {
                    lines.push(json!({ "stream": format!("Loaded image ID: {}\n", image.document.id) }));
                } else {
                    for reference in &image.refs {
                        lines.push(json!({ "stream": format!("Loaded image: {reference}\n") }));
                    }
                }
            }
            // Every image the archive really put in the store is allowed for the workspace that
            // imported it (an image administrator — the policy above), named by its first tag when it
            // has one and by its digest when it does not. One archive can carry several.
            let rules: Vec<String> = report
                .images
                .iter()
                .map(|image| {
                    image
                        .refs
                        .first()
                        .map(|reference| reference.to_string())
                        .unwrap_or_else(|| image.document.id.to_string())
                })
                .collect();
            lines.push(json!({
                "status": "ok",
                "format": report.format,
                "images": report.images.iter().map(|image| json!({
                    "image": image.document.id.to_string(),
                    "refs": image.refs.iter().map(|reference| reference.to_string()).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "stored_blobs": report.layers_stored,
                "reused_blobs": report.layers_reused,
                "note": super::allow_the_images_it_created(admin.workspaces.as_ref(), &workspace, &rules),
            }));
            let body = lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n") + "\n";
            (StatusCode::OK, [("content-type", "application/json")], body).into_response()
        }
        Ok(Err(err)) => conflict(&err),
        Err(err) => internal(&format!("the import did not run: {err}")),
    }
}

/// `GET /images/{name}/get` — `docker save`: the image as an archive every `docker load` reads.
pub(crate) async fn save_image(admin: Arc<Admin>, headers: HeaderMap, name: String) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let store = admin.manager.store().clone();
    let digest = match store.resolve_selector(&name) {
        Ok(digest) => digest,
        Err(err) => return bad_request(&err),
    };
    let Some(digest) = digest else {
        return not_found(&format!("no image '{name}' is in the store"));
    };
    if let Err(response) = admin.judge(&workspace, &Action::SaveImage { reference: name.clone(), digest: Some(digest.clone()) }) {
        return response;
    }
    let document = match store.get_image(&digest) {
        Ok(document) => document,
        Err(err) => return not_found(&err),
    };
    export_documents(admin, store, vec![document]).await
}

/// The query `docker tag` sends: the repository and the tag, separately.
#[derive(Debug, Deserialize)]
pub(crate) struct TagQuery {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    tag: Option<String>,
}

/// `POST /images/{name}/tag` — `docker tag`: another name for the same image.
///
/// A **store** act (it changes the names every workspace sees), judged like the rest of them. The tag
/// itself is the store's own `add_ref`, which moves a tag that already pointed somewhere else and reports
/// what it moved from — the same call a pull and a build use.
pub(crate) async fn tag_image(admin: Arc<Admin>, headers: HeaderMap, name: String, query: TagQuery) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let store = admin.manager.store().clone();
    let digest = match store.resolve_selector(&name) {
        Ok(digest) => digest,
        Err(err) => return bad_request(&err),
    };
    let Some(digest) = digest else {
        return not_found(&format!("no image '{name}' is in the store"));
    };
    let (Some(repo), Some(tag)) = (query.repo.as_deref(), query.tag.as_deref()) else {
        return bad_request("`docker tag` needs `repo` and `tag` (the new name's two halves)");
    };
    if repo.is_empty() || tag.is_empty() {
        return bad_request("`docker tag` needs `repo` and `tag` (the new name's two halves)");
    }
    let target = match harness_docker_images::ImageRef::parse(&format!("{repo}:{tag}")) {
        Ok(target) => target,
        Err(err) => return bad_request(&err),
    };
    if let Err(response) = admin.judge(&workspace, &Action::TagImage { reference: name.clone(), target: target.to_string() }) {
        return response;
    }
    match store.add_ref(&digest, target.clone()) {
        Ok(moved_from) => {
            harness_log::info(
                "harness-docker-admin",
                format!(
                    "tagged {name} ({digest}) as {target}{}",
                    match &moved_from {
                        Some(previous) => format!(" (it pointed at {previous})"),
                        None => String::new(),
                    }
                ),
            );
            (StatusCode::CREATED, ()).into_response()
        }
        Err(err) => conflict(&err),
    }
}

/// The query `docker commit` sends.
#[derive(Debug, Deserialize)]
pub(crate) struct CommitQuery {
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    author: Option<String>,
    /// The configuration changes, each written like a Dockerfile instruction (`CMD ["x"]`, `ENV a=b`…).
    #[serde(default, deserialize_with = "one_or_many")]
    changes: Vec<String>,
    /// Whether the client asked for the container to be frozen while its filesystem is copied.
    #[serde(default)]
    pause: Option<String>,
}

/// `POST /commit` — `docker commit`: an image from a container's filesystem.
///
/// The container's overlay **upper** is the diff, exactly as it is for a build, so the engine that turns
/// one into a layer is the same code. `changes` are the metadata instructions a commit may carry, parsed
/// by the same Dockerfile parser; anything else in them is refused rather than ignored.
pub(crate) async fn commit_container(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Query(query): Query<CommitQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let Some(container) = query.container.filter(|container| !container.is_empty()) else {
        return bad_request("`docker commit` needs `container` (the container to commit)");
    };
    if let Some(pause) = &query.pause {
        // Honoured in the only sense this runtime has: the copy is taken while the container keeps
        // running (a freeze would need the container's own processes stopped, which is P6's `pause`).
        let _ = pause;
    }
    if let Err(response) = admin.judge(&workspace, &Action::Commit { id: container.clone() }) {
        return response;
    }
    let tags = match query
        .repo
        .as_deref()
        .filter(|repo| !repo.is_empty())
        .map(|repo| {
            let tag = query.tag.as_deref().filter(|tag| !tag.is_empty()).unwrap_or("latest");
            harness_docker_images::ImageRef::parse(&format!("{repo}:{tag}"))
        })
        .transpose()
    {
        Ok(tags) => tags.into_iter().collect::<Vec<_>>(),
        Err(err) => return bad_request(&err),
    };
    let request = harness_docker_build::CommitRequest {
        container,
        tags,
        comment: query.comment.clone(),
        author: query.author.clone(),
        changes: query.changes.clone(),
    };
    // The name the committed image will be allowed by: the tag the client gave, or its digest — the
    // only name it has when `docker commit` named no repository.
    let tag_rule = request.tags.first().map(|reference| reference.to_string());
    let manager = Arc::clone(&admin.manager);
    let reference = workspace.reference.clone();
    let committed = tokio::task::spawn_blocking(move || {
        harness_docker_build::commit_container(&manager, &reference, &request)
    })
    .await;
    match committed {
        Ok(Ok(image)) => {
            let rule = tag_rule.unwrap_or_else(|| image.id.to_string());
            (
                StatusCode::CREATED,
                axum::Json(json!({
                    "Id": image.id.to_string(),
                    // Only reached with the image in the store, and only an image administrator gets
                    // past the policy above.
                    "note": admin.note_the_created_image(&workspace, &rule),
                })),
            )
                .into_response()
        }
        Ok(Err(err)) => bad_request(&err),
        Err(err) => internal(&format!("the commit did not run: {err}")),
    }
}

/// The query `docker save` sends: `?names=<name>[,<name>…]` (Docker's own API route is
/// `GET /images/get`, and an empty `names` is what it sends for "everything").
#[derive(Debug, Deserialize)]
pub(crate) struct SaveQuery {
    #[serde(default)]
    names: Option<String>,
}

/// `GET /images/get` — `docker save`, which exports **every** name it was given in one archive.
///
/// This is the route the client actually uses (`GET /images/{name}/get` is the older per-image one);
/// it is a single-segment `/images/…` path, so without a route of its own the removal route would
/// answer it a bare `405` — the same shadowing the image doors had.
pub(crate) async fn save_images(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Query(query): Query<SaveQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let store = admin.manager.store().clone();
    let names: Vec<String> = query
        .names
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    if names.is_empty() {
        return bad_request("`docker save` needs `names` (the images to export)");
    }
    let mut documents = Vec::new();
    for name in &names {
        let digest = match store.resolve_selector(name) {
            Ok(digest) => digest,
            Err(err) => return bad_request(&err),
        };
        let Some(digest) = digest else {
            return not_found(&format!("no image '{name}' is in the store"));
        };
        if let Err(response) =
            admin.judge(&workspace, &Action::SaveImage { reference: name.clone(), digest: Some(digest.clone()) })
        {
            return response;
        }
        match store.get_image(&digest) {
            Ok(document) => documents.push(document),
            Err(err) => return not_found(&err),
        }
    }
    export_documents(admin, store, documents).await
}

/// Write the documents into one archive, stream it back, and answer with its length.
pub(crate) async fn export_documents(
    admin: Arc<Admin>,
    store: harness_docker_images::ImageStore,
    documents: Vec<harness_docker_images::ImageDocument>,
) -> Response {
    // The archive is written to a file and then streamed: the export inflates each gzip layer, and a
    // file is what `tar` needs to know a layer's size before it writes the header.
    let path = store.incoming_dir().join(format!("save-{}.tar", uuid::Uuid::new_v4()));
    if let Err(err) = fs::create_dir_all(store.incoming_dir()) {
        return internal(&format!("cannot prepare the export: {err}"));
    }
    let export_path = path.clone();
    let written = tokio::task::spawn_blocking(move || {
        let file = fs::File::create(&export_path)
            .map_err(|err| format!("cannot write the archive to {}: {err}", export_path.display()))?;
        harness_docker_images::export_archive(&store, &documents, file)
    })
    .await;
    let _ = &admin;
    match written {
        Ok(Ok(report)) => {
            harness_log::info(
                "harness-docker-admin",
                format!(
                    "exported {} image(s) ({} layer(s)) as {} bytes",
                    report.refs.len().max(1),
                    report.layers,
                    report.bytes
                ),
            );
            // The file is streamed and **not** deleted here: the response reads it as it goes, and the
            // store's `incoming/` is swept at the next start (which is what that directory is for). The
            // length is given, because a streamed body would otherwise be chunked — and an archive with a
            // known size is one a client can show progress for.
            let mut response = (StatusCode::OK, Body::from_stream(file_stream(path, 0, report.bytes))).into_response();
            response.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/x-tar"),
            );
            response.headers_mut().insert(
                axum::http::header::CONTENT_LENGTH,
                axum::http::HeaderValue::from_str(&report.bytes.to_string())
                    .unwrap_or_else(|_| axum::http::HeaderValue::from_static("0")),
            );
            response
        }
        Ok(Err(err)) => conflict(&err),
        Err(err) => internal(&format!("the export did not run: {err}")),
    }
}

/// Stream `length` bytes of `path` from `start`, a chunk at a time — a media file's helper, here for an
/// archive that must not be held in memory.
pub(crate) fn file_stream(
    path: std::path::PathBuf,
    start: u64,
    length: u64,
) -> impl futures::Stream<Item = Result<axum::body::Bytes, std::io::Error>> {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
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
                            return Some((Err(std::io::Error::other("could not seek the archive")), (path, offset, 0, None)));
                        }
                        file
                    }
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

/// `GET /images/{name}/history` — `docker history`: how the image was made, from its own configuration.
///
/// The layers' sizes are matched to the history entries that are not marked `empty_layer`, in order —
/// which is exactly how Docker pairs them — so the SIZE column is the layer's real size rather than a
/// zero. An image whose configuration records **no** history (a loaded archive) gets one entry per layer,
/// saying so, because a blank table would look like an image that was never made.
pub(crate) async fn history(admin: Arc<Admin>, headers: HeaderMap, name: String) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let store = admin.manager.store().clone();
    let digest = match store.resolve_selector(&name) {
        Ok(digest) => digest,
        Err(err) => return bad_request(&err),
    };
    let Some(digest) = digest else {
        return not_found(&format!("no image '{name}' is in the store"));
    };
    if let Err(response) = admin.judge(&workspace, &Action::InspectImage { reference: name.clone(), digest: Some(digest.clone()) }) {
        return response;
    }
    let document = match store.get_image(&digest) {
        Ok(document) => document,
        Err(err) => return not_found(&err),
    };
    let config_text = match fs::read_to_string(store.blob_path(&document.config)) {
        Ok(text) => text,
        Err(err) => return internal(&format!("cannot read the image's configuration: {err}")),
    };
    let config: serde_json::Value = match serde_json::from_str(&config_text) {
        Ok(config) => config,
        Err(err) => return internal(&format!("the image's configuration is not JSON: {err}")),
    };
    let tags: Vec<String> = document.refs.iter().map(|reference| reference.to_string()).collect();
    let recorded = config["history"].as_array().cloned().unwrap_or_default();
    let mut rows = Vec::new();
    if recorded.is_empty() {
        for (index, layer) in document.layers.iter().enumerate() {
            rows.push(json!({
                "Id": layer.digest.to_string(),
                "Created": created_seconds(&config),
                "CreatedBy": "the image as it arrived (its configuration records no history)",
                "Tags": if index + 1 == document.layers.len() { tags.clone() } else { Vec::new() },
                "Size": layer.size,
                "Comment": "",
            }));
        }
    } else {
        // The layers, in the order the history names them (an entry with `empty_layer` has none).
        let mut layers = document.layers.iter();
        let last = recorded.len();
        for (index, entry) in recorded.iter().enumerate() {
            let empty = entry["empty_layer"].as_bool().unwrap_or(false);
            let layer = if empty { None } else { layers.next() };
            rows.push(json!({
                "Id": layer.map(|layer| layer.digest.to_string()).unwrap_or_else(|| "<missing>".to_string()),
                "Created": entry["created"].as_str().map(rfc3339_seconds).unwrap_or_else(|| created_seconds(&config)),
                "CreatedBy": entry["created_by"].as_str().unwrap_or(""),
                "Tags": if index + 1 == last { tags.clone() } else { Vec::new() },
                "Size": layer.map(|layer| layer.size).unwrap_or(0),
                "Comment": entry["comment"].as_str().unwrap_or(""),
            }));
        }
    }
    axum::Json(rows).into_response()
}

/// The image's creation time as the seconds a client reads.
pub(crate) fn created_seconds(config: &serde_json::Value) -> u64 {
    config["created"].as_str().map(rfc3339_seconds).unwrap_or(0)
}

pub(crate) fn rfc3339_seconds(text: &str) -> u64 {
    chrono::DateTime::parse_from_rfc3339(text).map(|time| time.timestamp().max(0) as u64).unwrap_or(0)
}

/// `DELETE /images/{name}` — remove an image, and reclaim the layers no other image names.
pub(crate) async fn remove_image(admin: Arc<Admin>, headers: HeaderMap, name: String) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::RemoveImage { reference: name.clone() }) {
        return response;
    }
    // A tag, or a bare digest — which is what `docker rmi sha256:…` sends, and which the same helper
    // reads as the digest it is rather than as the repository `sha256`.
    let digest = match admin.manager.store().resolve_selector(&name) {
        Ok(digest) => digest,
        Err(err) => return bad_request(&err),
    };
    let Some(digest) = digest else {
        return not_found(&format!("no image '{name}' is in the store"));
    };
    match admin.manager.store().remove_image(&digest) {
        // The blobs go only when no remaining image names them (the catalogue **is** the reference
        // count), which is why removal and collection are two steps.
        Ok(true) => match admin.manager.store().garbage_collect() {
            Ok(collected) => axum::Json(json!([{ "Deleted": digest.to_string() }, { "Untagged": name }, { "Blobs": collected.len() }])).into_response(),
            Err(err) => internal(&err),
        },
        Ok(false) => not_found(&format!("no image '{name}' is in the store")),
        Err(err) => internal(&err),
    }
}
