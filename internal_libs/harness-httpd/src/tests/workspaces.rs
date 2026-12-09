//! The workspace configuration surface: switches, images, containers, env.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

/// A hub with a container manager over the **same** store directory the hub itself reads, so an
/// image seeded through the manager is an image the front end's catalogue lists.
fn hub_with_containers(tag: &str) -> SessionHub {
    let hub = hub_with_db(tag);
    let store = harness_docker_images::ImageStore::new(hub.database().root().join("container-images"));
    let manager = Arc::new(harness_docker_containers::ContainerManager::new(
        hub.database().root().join("runtime/containers"),
        store,
        Arc::new(NotebookRuntime),
    ));
    hub.with_containers(manager)
}

/// An image in that store, tagged `alpine:3.20`, with one tiny layer.
fn seed_an_image(hub: &SessionHub) -> harness_docker_images::ImageDocument {
    let store = hub.container_manager().expect("a manager").store();
    let config = store.put_blob_bytes(b"a config").expect("the config");
    // A real tar, because the notebook test **runs** the image: `create` unpacks its layers, and a
    // handful of bytes that is not an archive is refused ("damaged") rather than unpacked.
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "etc/motd", &b"hello"[..]).expect("a tar entry");
    let archive = builder.into_inner().expect("the archive");
    let layer = store.put_blob_bytes(&archive).expect("the layer");
    let mut image = harness_docker_images::ImageDocument::new(
        harness_docker_images::Digest::of_bytes(b"a manifest for the notebook"),
        "application/vnd.oci.image.manifest.v1+json",
        harness_docker_images::Platform::host(),
        config,
        harness_docker_images::ImageConfig { cmd: vec!["/bin/true".to_string()], ..Default::default() },
        vec![harness_docker_images::Layer {
            digest: layer,
            size: archive.len() as u64,
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        }],
        "docker.io",
    );
    image.add_ref(harness_docker_images::ImageRef::parse("alpine:3.20").expect("a reference"));
    store.put_image(&image).expect("the image");
    image
}

/// Build a `DELETE /api/...?query` request: the session is in the **query**, as every
/// session-scoped route in this file reads it with `query_param`.
fn delete_url(uri: &str) -> Request<Body> {
    Request::builder().method("DELETE").uri(uri).body(Body::empty()).unwrap()
}

/// Build a `GET /api/...?query` request.
/// The workspace as the API lists it (the settings dialog reads the list, not a per-workspace GET).
async fn the_workspace(app: &Router, ws_id: &str) -> serde_json::Value {
    let (status, body) = question_api(app, goal_get("/api/workspaces")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.as_array()
        .expect("a list of workspaces")
        .iter()
        .find(|workspace| workspace["id"] == ws_id)
        .cloned()
        .unwrap_or_else(|| panic!("no workspace '{ws_id}' in {body}"))
}

/// The GPU device nodes this host has, listed independently of the harness's own enumeration: the
/// NVIDIA nodes, any render node, and `/dev/kfd`. Used to state what a GPU host must report.
fn host_gpu_nodes() -> Vec<String> {
    let mut nodes: Vec<String> = ["nvidiactl", "nvidia-uvm", "nvidia-uvm-tools", "kfd"]
        .iter()
        .map(|name| format!("/dev/{name}"))
        .filter(|path| std::path::Path::new(path).exists())
        .collect();
    for entry in std::fs::read_dir("/dev").into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let numbered = name
            .strip_prefix("nvidia")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
        if numbered {
            nodes.push(format!("/dev/{name}"));
        }
    }
    for entry in std::fs::read_dir("/dev/dri").into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("renderD") {
            nodes.push(format!("/dev/dri/{name}"));
        }
    }
    nodes.sort();
    nodes
}

#[tokio::test]
async fn the_workspace_api_configures_the_gpu_switch_and_reports_what_it_buys() {
    // The third workspace attribute, over the same single write as the other two. The switch is a
    // boolean; whether it *buys* a device is the host's and the deployment's answer, which is what
    // `GET /api/gpu` adds — here on a host with no GPU (this one), it says so.
    let hub = hub_with_db("workspace-gpu").with_gpu_classes(harness_sandbox::gpu::GpuClass::ALL.to_vec());
    let ws = hub.create_workspace("train", "/proj/train").unwrap();
    let session = hub.create_session(&ws.id, "chat").unwrap();
    route_session(&hub, &session.id);
    let app = router(hub.clone());

    assert!(!hub.workspace_gpu(&session.id), "a new workspace has no GPU access");

    // The dialog's gesture: `PATCH` the switch, and the reply carries it.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{}", ws.id), serde_json::json!({ "gpu": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["gpu"], true, "{body}");
    assert_eq!(body["name"], "train", "a field the caller omits is left alone: {body}");
    assert!(hub.workspace_gpu(&session.id), "and the session resolves it through its workspace");

    // The status: the switch, the deployment's ceiling, the devices that exist, and the reason when
    // there are none. The device list is the **host's**, so this asks the host instead of assuming:
    // it used to assert an empty list because the host was believed GPU-less — which was only true
    // because the enumeration filtered real device nodes out (`gpu::is_device_node`). A GPU-less host
    // must still say why, and a host with a GPU must report what it has, never a `card*` node.
    let (status, body) = question_api(&app, goal_get(&format!("/api/gpu?session_id={}", session.id))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace"], true, "{body}");
    assert_eq!(body["classes"], "render,nvidia,kfd", "{body}");
    let host_nodes = host_gpu_nodes();
    let listed: Vec<String> = body["devices"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|device| device.as_str().map(str::to_string))
        .collect();
    if host_nodes.is_empty() {
        assert_eq!(body["devices"], serde_json::json!([]), "{body}");
        assert_eq!(body["available"], false, "{body}");
        assert!(
            body["reason"].as_str().unwrap_or_default().contains("no GPU device"),
            "the reason names the host: {body}",
        );
    } else {
        assert_eq!(body["available"], true, "a host with GPU nodes buys them: {body}");
        assert!(body["reason"].is_null(), "there is nothing to explain: {body}");
        assert!(!listed.is_empty(), "the host's nodes are reported: {body}");
        assert!(
            listed.iter().all(|device| !device.contains("card")),
            "a card node is never granted: {body}",
        );
        for device in &listed {
            assert!(host_nodes.contains(device), "{device} is not a node this host has: {body}");
        }
    }

    // Switching it off again: the status says the switch is the reason, not the host.
    question_api(&app, goal_patch(&format!("/api/workspaces/{}", ws.id), serde_json::json!({ "gpu": false }))).await;
    let (_, body) = question_api(&app, goal_get(&format!("/api/gpu?session_id={}", session.id))).await;
    assert_eq!(body["workspace"], false, "{body}");
    assert!(
        body["reason"].as_str().unwrap_or_default().contains("switched off"),
        "{body}",
    );

    // A deployment with the class ceiling at `none`: the switch can be on and still buy nothing.
    let off_hub = hub_with_db("workspace-gpu-none");
    let ws = off_hub.create_workspace("train", "/proj/train").unwrap();
    let session = off_hub.create_session(&ws.id, "chat").unwrap();
    route_session(&off_hub, &session.id);
    off_hub
        .configure_workspace(&ws.id, WorkspaceSettings { gpu: Some(true), ..WorkspaceSettings::default() })
        .expect("the switch turns on");
    let app = router(off_hub.clone());
    let (_, body) = question_api(&app, goal_get(&format!("/api/gpu?session_id={}", session.id))).await;
    assert_eq!(body["workspace"], true, "{body}");
    assert_eq!(body["classes"], "", "no class is reachable: {body}");
    assert!(
        body["reason"].as_str().unwrap_or_default().contains("--gpu-classes none"),
        "{body}",
    );

    let _ = std::fs::remove_dir_all(temp_db("workspace-gpu"));
    let _ = std::fs::remove_dir_all(temp_db("workspace-gpu-none"));
}

#[tokio::test]
async fn the_api_lists_the_image_catalogue_the_workspace_dialog_offers() {
    // The dialog's image table is built from this route, so it must answer what the store holds —
    // the digest a rule is written against, the tags a person recognises, and enough to choose by.
    let (hub, session) = hub_with_a_session("container-images");
    let _ = session;
    let store = hub.container_images().clone();
    // An image in the store, seeded the way a pull leaves one.
    let config = store.put_blob_bytes(b"a config").expect("the config");
    let layer = store.put_blob_bytes(b"a layer").expect("the layer");
    let mut image = harness_docker_images::ImageDocument::new(
        harness_docker_images::Digest::of_bytes(b"a manifest"),
        "application/vnd.oci.image.manifest.v1+json",
        harness_docker_images::Platform::host(),
        config,
        harness_docker_images::ImageConfig { cmd: vec!["/bin/true".to_string()], ..Default::default() },
        vec![harness_docker_images::Layer {
            digest: layer,
            size: 7,
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        }],
        "docker.io",
    );
    image.add_ref(harness_docker_images::ImageRef::parse("alpine:3.20").expect("a reference"));
    store.put_image(&image).expect("the image");

    let app = router(hub.clone());
    let (status, body) = question_api(&app, goal_get("/api/container-images")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body["images"].as_array().expect("a list of images");
    assert_eq!(listed.len(), 1, "{body}");
    assert_eq!(listed[0]["id"], image.id.to_string(), "{body}");
    // The tag and the name come back **completed**, because that is the reference the store holds:
    // `alpine:3.20` and `docker.io/library/alpine:3.20` are the same image, and the completed form is
    // what a pull records.
    assert_eq!(listed[0]["tags"][0], "docker.io/library/alpine:3.20", "{body}");
    assert_eq!(listed[0]["name"], "docker.io/library/alpine:3.20", "the name a person picks by: {body}");
    assert_eq!(listed[0]["platform"], harness_docker_images::Platform::host().key(), "{body}");

    // A harness with no store answers an empty list rather than an error: the dialog shows no
    // images, which is the truth.
    let (hub, _session) = hub_with_a_session("container-images-empty");
    let app = router(hub.clone());
    let (status, body) = question_api(&app, goal_get("/api/container-images")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["images"].as_array().expect("a list").len(), 0, "{body}");
}

#[tokio::test]
async fn the_api_says_how_to_reach_the_admin_port_and_where_a_workspace_s_socket_is() {
    // The two things a dialog shows an operator who wants to drive containers by hand
    // (`specs/feature-sandboxed-containers.md` §6.1/§8.2): the `docker context` line for the
    // deployment's admin port, and the socket a command inside one workspace's sandbox talks to.
    let (hub, session) = hub_with_a_session("container-admin-route");
    let app = router(hub.clone());

    // A deployment that serves no admin port says so: the front end must not print a context line
    // that could not connect.
    let (status, body) = question_api(&app, goal_get("/api/container-admin")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false, "{body}");

    // When the deployment does serve one, the reply is the endpoint it built — the real port, the
    // real paths and the line to paste.
    let endpoint = harness_docker_admin::api::AdminEndpoint {
        port: 2376,
        host: "127.0.0.1".to_string(),
        ca: "/db/tls/ca.pem".to_string(),
        cert: "/db/docker-admin/client.pem".to_string(),
        key: "/db/docker-admin/client-key.pem".to_string(),
        context_command: "docker context create harness --docker host=tcp://127.0.0.1:2376".to_string(),
    };
    let hub = hub.clone().with_container_admin(endpoint);
    let app = router(hub.clone());
    let (status, body) = question_api(&app, goal_get("/api/container-admin")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true, "{body}");
    assert_eq!(body["port"], 2376, "{body}");
    assert_eq!(body["cert"], "/db/docker-admin/client.pem", "{body}");
    assert!(body["context_command"].as_str().unwrap_or_default().contains("tcp://127.0.0.1:2376"), "{body}");

    // The workspace socket: off with the switch off, and naming the path and the `DOCKER_HOST` a
    // sandboxed command uses once it is on.
    let ws_id = hub.snapshot(&session).expect("session").workspace;
    let (status, body) = question_api(&app, goal_get(&format!("/api/workspaces/{ws_id}/container-socket"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false, "{body}");
    assert!(
        body["reason"].as_str().unwrap_or_default().contains("containers switch is off"),
        "the refusal names the switch: {body}"
    );

    question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "containers": true })),
    )
    .await;
    let (status, body) = question_api(&app, goal_get(&format!("/api/workspaces/{ws_id}/container-socket"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true, "{body}");
    assert_eq!(body["socket_inside"], CONTAINER_SOCKET_INSIDE, "{body}");
    assert_eq!(body["docker_host"], format!("unix://{CONTAINER_SOCKET_INSIDE}"), "{body}");
    assert!(
        body["socket"].as_str().unwrap_or_default().ends_with(&format!(
            "containers/{}/docker.sock",
            harness_docker_containers::workspace_key(&ws_id)
        )),
        "the host path is the workspace's own, under its short key: {body}"
    );
    assert_eq!(body["served"], false, "nothing has bound it in this test: {body}");

    // An id nobody configured is an error naming it, not an empty socket path.
    let (status, body) = question_api(&app, goal_get("/api/workspaces/nope/container-socket")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("nope"), "{body}");
}

#[tokio::test]
async fn the_notebook_lists_stops_removes_and_logs_one_workspaces_containers() {
    // The Containers tab (`specs/feature-sandboxed-containers.md` §8.2/§8.3): the container routes a
    // session's own notebook uses, all judged by the **workspace** policy the socket and the agent's
    // tools use — so the tab can do what the workspace may do and nothing more.
    let hub = hub_with_containers("notebook-containers");
    let image = seed_an_image(&hub);
    let ws = hub.create_workspace("proj", "/proj").expect("the workspace");
    let session = hub.create_session(&ws.id, "chat").expect("the session").id;
    let digest = image.id.to_string();
    hub.configure_workspace(
        &ws.id,
        WorkspaceSettings {
            containers: Some(true),
            allowed_images: Some(vec![harness_database::AllowedImage {
                rule: digest.clone(),
                digest: Some(digest.clone()),
            }]),
            image_admin: Some(true),
            ..WorkspaceSettings::default()
        },
    )
    .expect("the container switches turn on");
    let app = router(hub.clone());

    // Empty to begin with, and it says which workspace it is about.
    let (status, body) = question_api(&app, goal_get(&format!("/api/containers?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["enabled"], true, "{body}");
    assert_eq!(body["workspace"], ws.id, "{body}");
    assert_eq!(body["containers"].as_array().expect("a list").len(), 0, "{body}");
    // The workspace's **own** grants travel with the listing, so the tab can offer exactly what this
    // workspace may do: the store's verbs belong to the image-administrator switch, and the digests it
    // may run are what mark an image in the store as one it cannot use.
    assert_eq!(body["image_admin"], true, "the second switch comes with the answer: {body}");
    assert_eq!(
        body["allowed_images"],
        serde_json::json!([digest]),
        "and the digests this workspace may run: {body}"
    );

    // A container of the workspace — created through the manager, which is what the tools and the
    // socket do; this route is the read-and-manage half.
    let manager = hub.container_manager().expect("a manager").clone();
    let reference = harness_docker_containers::WorkspaceRef {
        id: ws.id.clone(),
        root: std::path::PathBuf::from(&ws.path),
    };
    manager
        .create(&reference, &image, &notebook_request("web", &session))
        .expect("the create");
    manager.start(&reference, "web").expect("the start");

    let (status, body) = question_api(&app, goal_get(&format!("/api/containers?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body["containers"].as_array().expect("a list");
    assert_eq!(listed.len(), 1, "{body}");
    assert_eq!(listed[0]["name"], "web", "{body}");
    assert_eq!(listed[0]["image"], digest, "the digest, because that is what cannot move: {body}");
    assert_eq!(listed[0]["state"], "running", "{body}");
    assert_eq!(listed[0]["session"], session, "the tab can show who started it: {body}");
    let id = listed[0]["id"].as_str().expect("an id").to_string();

    // The log, and the two controls. A container with nothing to say answers an empty log rather
    // than an error.
    let (status, body) =
        question_api(&app, goal_get(&format!("/api/containers/{id}/logs?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["logs"], "", "{body}");

    let (status, body) = question_api(
        &app,
        goal_post(&format!("/api/containers/{id}/stop?session_id={session}"), serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["container"]["state"], "exited", "stopped is recorded: {body}");

    let (status, body) = question_api(&app, delete_url(&format!("/api/containers/{id}?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["removed"], id, "{body}");
    let (_, body) = question_api(&app, goal_get(&format!("/api/containers?session_id={session}"))).await;
    assert_eq!(body["containers"].as_array().expect("a list").len(), 0, "and it is gone: {body}");

    // A route with no session, an unknown session, and a session whose workspace has the switch off
    // are each answered with their own sentence rather than an empty list that looks like "none".
    let (_, body) = question_api(&app, goal_get("/api/containers")).await;
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("needs a session_id"), "{body}");
    let (_, body) = question_api(&app, goal_get("/api/containers?session_id=nope")).await;
    assert!(body["error"].as_str().unwrap_or_default().contains("unknown session 'nope'"), "{body}");

    hub.configure_workspace(&ws.id, WorkspaceSettings { containers: Some(false), ..WorkspaceSettings::default() })
        .expect("the switch turns off");
    let (_, body) = question_api(&app, goal_get(&format!("/api/containers?session_id={session}"))).await;
    assert_eq!(body["status"], "error", "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("containers"),
        "the switch's own sentence: {body}"
    );
    assert_eq!(body["containers"].as_array().expect("a list").len(), 0, "{body}");
}

#[tokio::test]
async fn the_settings_api_writes_the_registry_list_without_the_secret() {
    // The registries surface (`specs/feature-sandboxed-containers.md` §8.3): deployment-wide, like the
    // providers, and the credential is a `${VAR}` **reference** — the list is read by a page, so it
    // must come back as it was written and never expanded.
    let hub = hub_with_containers("registries");
    let app = router(hub.clone());

    let (status, body) = question_api(&app, goal_get("/api/registries")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["registries"].as_array().expect("a list").len(), 0, "nothing is declared yet: {body}");

    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/registries",
            serde_json::json!({
                "name": "ghcr.io",
                "url": "https://ghcr.io",
                "username": "${GHCR_USER}",
                "password": "${GHCR_TOKEN}",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["registry"]["password_set"], true, "{body}");

    // It is on disk as a **reference**, next to the catalogue it belongs to, and the listing answers
    // the reference rather than a value.
    let file = hub.container_images().root().join("registries.yml");
    let text = std::fs::read_to_string(&file).expect("the file");
    assert!(text.contains("${GHCR_TOKEN}"), "{text}");
    let (_, body) = question_api(&app, goal_get("/api/registries")).await;
    assert_eq!(body["registries"][0]["password"], "${GHCR_TOKEN}", "{body}");
    assert_eq!(body["registries"][0]["host"], "ghcr.io", "matching uses the URL's host: {body}");

    // Re-saving the same name replaces it; a nameless one is refused with a sentence.
    let (_, body) = question_api(
        &app,
        goal_post("/api/registries", serde_json::json!({ "name": "ghcr.io", "username": "operator" })),
    )
    .await;
    assert_eq!(body["status"], "ok", "{body}");
    let (_, body) = question_api(&app, goal_get("/api/registries")).await;
    assert_eq!(body["registries"].as_array().expect("a list").len(), 1, "replaced, not appended: {body}");
    let (_, body) = question_api(&app, goal_post("/api/registries", serde_json::json!({ "name": "   " }))).await;
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("needs a name"), "{body}");

    // Removing one, and removing what is not there.
    let (_, body) = question_api(&app, delete_url("/api/registries/ghcr.io")).await;
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["removed"], "ghcr.io", "{body}");
    let (_, body) = question_api(&app, delete_url("/api/registries/ghcr.io")).await;
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("no registry"), "{body}");
    let (_, body) = question_api(&app, goal_get("/api/registries")).await;
    assert_eq!(body["registries"].as_array().expect("a list").len(), 0, "{body}");
}

#[tokio::test]
async fn the_notebook_pulls_and_removes_images_only_for_an_image_administrator() {
    // The other half of the tab: the **store**, which the policy opens only for a workspace the
    // operator marked as an image administrator (§7.4). Nothing here touches the network in the
    // refusal half — the policy is checked before any registry client is built — and the removal
    // runs against a real store.
    let hub = hub_with_containers("notebook-images");
    let image = seed_an_image(&hub);
    let ws = hub.create_workspace("proj", "/proj").expect("the workspace");
    let session = hub.create_session(&ws.id, "chat").expect("the session").id;
    hub.configure_workspace(&ws.id, WorkspaceSettings { containers: Some(true), image_admin: Some(false), ..WorkspaceSettings::default() })
        .expect("containers on, image administration off");
    let app = router(hub.clone());

    // An ordinary container workspace cannot pull: the sentence names the switch.
    let (status, body) = question_api(
        &app,
        goal_post(
            "/api/container-images/pull",
            serde_json::json!({ "session_id": session, "image": "alpine:3.20" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("cannot pull images"),
        "the refusal says a workspace cannot pull: {body}"
    );

    // …and it cannot remove one either, with the store's own sentence.
    let (_, body) = question_api(
        &app,
        delete_url(&format!("/api/container-images/{}?session_id={session}", image.id)),
    )
    .await;
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("image administrator"), "{body}");
    assert!(hub.container_manager().expect("a manager").store().has_image(&image.id), "it is still there");

    // With the switch on, the removal is real and reclaims what nobody else names.
    hub.configure_workspace(&ws.id, WorkspaceSettings { image_admin: Some(true), ..WorkspaceSettings::default() })
        .expect("the image-administrator switch turns on");
    let (status, body) = question_api(
        &app,
        delete_url(&format!("/api/container-images/{}?session_id={session}", image.id)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["removed"], image.id.to_string(), "{body}");
    assert!(!hub.container_manager().expect("a manager").store().has_image(&image.id), "gone");
    // …and the catalogue the dialog's table reads agrees.
    let (_, body) = question_api(&app, goal_get("/api/container-images")).await;
    assert_eq!(body["images"].as_array().expect("a list").len(), 0, "{body}");
}

/// One create request the notebook tests use: a stopped container named `name`, tagged with the
/// session that asked for it (a label, which is what the tab shows).
fn notebook_request(name: &str, session: &str) -> harness_docker_containers::CreateRequest {
    harness_docker_containers::CreateRequest {
        name: harness_docker_containers::normalize_name(name).expect("a name"),
        session: Some(session.to_string()),
        entrypoint: None,
        command: vec!["sleep".to_string(), "30".to_string()],
        env: Vec::new(),
        workdir: None,
        user: None,
        hostname: None,
        volumes: Vec::new(),
        binds: Vec::new(),
        ports: Vec::new(),
        exposed_ports: Vec::new(),
        labels: std::collections::BTreeMap::new(),
        tty: false,
        stdin_open: false,
        healthcheck: None,
        memory_limit: None,
        cpu_limit: None,
        auto_remove: false,
    }
}

#[tokio::test]
async fn the_workspace_api_writes_the_container_switch_and_its_allow_list() {
    // The operator's door to the feature (`specs/feature-sandboxed-containers.md` §7.4): the same
    // `PATCH /api/workspaces/{id}` the dialog uses, writing the switch and the image rules as one
    // change. Without this the feature is only reachable by editing the workspace document by hand.
    let (hub, session) = hub_with_a_session("workspace-containers");
    let ws_id = hub.snapshot(&session).expect("session").workspace;
    let app = router(hub.clone());
    let digest = format!("sha256:{}", "ab".repeat(32));

    // A new workspace: off, and nothing allowed — the safe default, and what the reply says.
    let body = the_workspace(&app, &ws_id).await;
    assert_eq!(body["containers"], false, "{body}");
    assert_eq!(body["allowed_images"], serde_json::json!([]), "{body}");

    // Turning it on with a list: a digest rule, a reference with the digest it resolved to, and a
    // repository wildcard — the three spellings the operator can write.
    let (status, body) = question_api(
        &app,
        goal_patch(
            &format!("/api/workspaces/{ws_id}"),
            serde_json::json!({
                "containers": true,
                "image_admin": true,
                "allowed_images": [
                    { "rule": digest, "digest": digest },
                    { "rule": "alpine:3.20", "digest": digest },
                    { "rule": "ghcr.io/owner/app/*" },
                ]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["containers"], true, "{body}");
    assert_eq!(body["image_admin"], true, "the second switch round-trips too: {body}");
    assert_eq!(body["allowed_images"].as_array().expect("a list").len(), 3, "{body}");
    assert_eq!(body["allowed_images"][0]["rule"], digest, "{body}");
    assert_eq!(body["allowed_images"][2]["digest"], serde_json::Value::Null, "a wildcard records no digest");

    // It is on disk, not only in the reply: a fresh read of the record has it.
    let workspace = hub.database().get_workspace(&ws_id).expect("the workspace");
    assert!(workspace.containers);
    assert_eq!(workspace.allowed_images.len(), 3);

    // A rule that means nothing is refused with a sentence, and **nothing** is written: a switch
    // turned on with a list that cannot be honoured is worse than a refusal.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "allowed_images": [{ "rule": "  " }] })),
    )
    .await;
    // The settings route answers its refusals as `{"status": "error", "error": "<sentence>"}` at
    // HTTP 200 — the dialog's own convention for this endpoint, which is what it reads.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("needs the rule"), "{body}");
    let body = the_workspace(&app, &ws_id).await;
    assert_eq!(body["allowed_images"].as_array().expect("a list").len(), 3, "the list is unchanged: {body}");

    // A half-written digest is refused too: the recorded digest is what the workspace was allowed,
    // so a value that is not a digest would grant something nobody can name.
    let (status, body) = question_api(
        &app,
        goal_patch(
            &format!("/api/workspaces/{ws_id}"),
            serde_json::json!({ "allowed_images": [{ "rule": "alpine:3.20", "digest": "sha256:not-a-digest" }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("not a sha256 digest"), "{body}");

    // And an empty list clears it, which is what puts a workspace back to nothing allowed.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "allowed_images": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["allowed_images"], serde_json::json!([]), "{body}");
    assert_eq!(body["containers"], true, "clearing the list does not turn the feature off: {body}");
}

#[tokio::test]
async fn the_workspace_api_configures_the_vm_switch_and_defaults_it_off() {
    // The fourth workspace attribute (`specs/qemu-vms-specs.md`), over the same single write as
    // the other three. Absent means off — reading an old file takes nothing away, because no
    // workspace has ever had a machine.
    let (hub, session) = hub_with_a_session("workspace-vm");
    let ws_id = hub.snapshot(&session).expect("session").workspace;
    let app = router(hub.clone());

    assert!(!hub.workspace_vm(&session), "a new workspace has no VMs");

    // Turning it on through the dialog's gesture: the reply carries the switch, and a field the
    // caller omitted is left alone.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"], true, "{body}");
    assert_eq!(
        body["desktop"], true,
        "a field the caller omits is left alone (this session's workspace has a desktop): {body}",
    );
    assert_eq!(body["name"], "proj", "and so is the name: {body}");
    assert!(hub.workspace_vm(&session), "and the session resolves it through its workspace");
    assert!(!hub.workspace_gpu(&session), "the GPU switch is its own attribute");

    // A rename does not disturb it, and switching it off is the same single write.
    question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "name": "vm-work" })),
    )
    .await;
    assert!(hub.workspace_vm(&session), "the rename keeps the switch");
    question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{ws_id}"), serde_json::json!({ "vm": false })),
    )
    .await;
    assert!(!hub.workspace_vm(&session));

    let _ = std::fs::remove_dir_all(temp_db("workspace-vm"));
}

/// A workspace's **environment variables** over the API: the operator's list round-trips, and a
/// name the harness owns (or a duplicate) is refused with a sentence rather than stored.
#[tokio::test]
async fn the_workspaces_environment_variables_are_stored_validated_and_answered_back() {
    let hub = hub_with_db("ws-env");
    let app = router(hub.clone());
    let ws = hub.create_workspace("env", "/env").expect("workspace");

    let (status, body) = question_api(
        &app,
        goal_patch(
            &format!("/api/workspaces/{}", ws.id),
            serde_json::json!({
                "env": [
                    { "name": "REGISTRY", "value": "registry.internal" },
                    { "name": "PROXY", "value": "http://${HOST}:3128" }
                ]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["env"][0]["name"], "REGISTRY", "{body}");
    assert_eq!(body["env"][1]["value"], "http://${HOST}:3128", "stored as written, expanded per command: {body}");

    // It is on the record, so the next reader (the settings dialog, the command spawner) sees it.
    let listed = question_api(&app, goal_get("/api/workspaces")).await;
    let stored = listed.1.as_array().and_then(|all| all.iter().find(|w| w["id"] == ws.id)).cloned().unwrap_or_default();
    assert_eq!(stored["env"].as_array().map(Vec::len), Some(2), "{stored}");

    // A name the harness owns, and one set twice: refused, and nothing is written.
    for bad in [
        serde_json::json!([{ "name": "DISPLAY", "value": ":1" }]),
        serde_json::json!([{ "name": "PATH", "value": "/a" }, { "name": "PATH", "value": "/b" }]),
        serde_json::json!([{ "name": "2FA", "value": "x" }]),
    ] {
        let (status, body) = question_api(
            &app,
            goal_patch(&format!("/api/workspaces/{}", ws.id), serde_json::json!({ "env": bad })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the API answers its refusals as a body: {body}");
        assert_eq!(body["status"], "error", "{body}");
    }
    let after = hub.database().get_workspace(&ws.id).expect("workspace");
    assert_eq!(after.env.len(), 2, "a refused write changes nothing: {after:?}");

    // An empty list is how the operator takes them all away.
    let (status, body) = question_api(
        &app,
        goal_patch(&format!("/api/workspaces/{}", ws.id), serde_json::json!({ "env": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["env"].as_array().map(Vec::len), Some(0), "{body}");
}

#[tokio::test]
async fn the_workspace_api_configures_the_desktop_switch() {
    // The front end's workspace dialog sends only what the operator changed; a field it omits is
    // left alone, and a new workspace starts without a desktop.
    let dir = temp_db("configure-ws-desktop");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let app = router(hub.clone());

    let (status, body) = goal_api(
        &app,
        goal_post("/api/workspaces", serde_json::json!({ "name": "plain", "path": dir.join("plain").to_string_lossy(), "create": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["workspace"]["id"].as_str().expect("an id").to_string();
    assert_eq!(body["workspace"]["desktop"], serde_json::json!(false), "a new workspace has no desktop: {body}");

    // Turning it on.
    let (status, body) = goal_api(
        &app,
        goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "desktop": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["desktop"], serde_json::json!(true), "{body}");
    let stored = hub.list_workspaces().into_iter().find(|w| w.id == id).expect("the workspace");
    assert!(stored.desktop, "and the file agrees");

    // Renaming does not disturb it.
    let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "name": "renamed" }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "renamed", "{body}");
    assert_eq!(body["desktop"], serde_json::json!(true), "the switch is untouched: {body}");

    // And off again.
    let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "desktop": false }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["desktop"], serde_json::json!(false), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_reserved_admin_workspace_is_made_once_with_the_switches_the_admin_surface_needs() {
    use harness_docker_admin::api::Workspaces as _;

    let hub = hub_with_containers("admin-workspace");
    assert!(hub.admin_workspace().is_none(), "a fresh deployment has none yet");

    let workspace = hub.ensure_admin_workspace().expect("the reserved workspace");
    assert_eq!(workspace.name, "harness-admin");
    assert!(workspace.containers, "the admin surface's containers need the switch");
    assert!(workspace.image_admin, "and the store's door");
    assert!(std::path::Path::new(&workspace.path).is_dir(), "its root is made under the database");
    assert!(
        workspace.path.contains("admin-workspace"),
        "the root belongs to the deployment, not a project: {}",
        workspace.path
    );

    // **Archived**, so the operator's workspace list does not show it …
    assert!(
        !hub.list_workspaces().iter().any(|listed| listed.id == workspace.id),
        "the panel's list leaves the reserved workspace out"
    );
    assert_eq!(
        hub.get_workspace(&workspace.id).expect("by id").visibility,
        harness_database::VISIBILITY_ARCHIVED,
        "which is the visibility switch, not a name filter"
    );

    // … while the deployment still finds it, and the admin surface resolves a client that names no
    // workspace to it (§6.1).
    assert!(hub.admin_workspace().is_some(), "the lookup reads archived workspaces too");
    let view = hub.admin_default().expect("the admin default");
    assert_eq!(view.reference.id, workspace.id);
    assert!(view.enabled, "the switch the policy reads is on");

    // Asking again leaves exactly one, and does not un-archive it.
    let again = hub.ensure_admin_workspace().expect("idempotent");
    assert_eq!(again.id, workspace.id);
    assert_eq!(
        hub.database()
            .list_workspaces_with_archived()
            .expect("every workspace")
            .iter()
            .filter(|workspace| workspace.name == "harness-admin")
            .count(),
        1,
        "one reserved workspace, ever"
    );
    assert_eq!(
        hub.get_workspace(&workspace.id).expect("by id").visibility,
        harness_database::VISIBILITY_ARCHIVED,
        "and a second ensure does not bring it back into the list"
    );

    // **It may build from anything the store holds** (`*`): the operator's own port is where
    // `docker pull X` and then `docker build FROM X` is the whole workflow, with no second step to grant
    // the image — the store bridge's registry resolves the wildcard against the catalogue on every
    // request, so a pull a moment ago is already allowed. The workspace view the admin surface builds
    // with carries the same rule, which is what makes it reach the daemon's bridge.
    assert_eq!(again.allowed_images.len(), 1, "{:?}", again.allowed_images);
    assert_eq!(again.allowed_images[0].rule, "*");
    assert_eq!(again.allowed_images[0].digest, None, "a wildcard is resolved live, not pinned");
    assert_eq!(
        view.allow.values(),
        vec!["*"],
        "and the view the admin surface builds its store bridge with carries the same rule"
    );
}

#[tokio::test]
async fn an_image_a_workspace_created_is_allowed_for_it_in_its_own_settings() {
    // What an **image administrator**'s own pull or build does once the image is really in the store:
    // the workspace is allowed it, so the operator does not have to open this dialog and copy the
    // reference in by hand before the image can run — and the dialog shows the rule it wrote.
    let hub = hub_with_containers("auto-allow");
    let image = seed_an_image(&hub);
    let ws = hub.create_workspace("proj", "/proj").expect("the workspace");
    hub.configure_workspace(&ws.id, WorkspaceSettings { containers: Some(true), image_admin: Some(true), ..WorkspaceSettings::default() })
        .expect("containers on, image administration on");
    let app = router(hub.clone());

    // The one write every door makes (`Workspaces::allow_image`), with the reference the client used.
    let workspaces: &dyn harness_docker_admin::api::Workspaces = &hub;
    workspaces.allow_image(&ws.id, "alpine:3.20").expect("the image is allowed");

    // The settings dialog reads the list: the rule is there, with the digest it stood for — the same
    // shape a hand-written rule has.
    let listed = the_workspace(&app, &ws.id).await;
    let rules = listed["allowed_images"].as_array().expect("the rules");
    assert_eq!(rules.len(), 1, "{listed}");
    assert_eq!(rules[0]["rule"], "alpine:3.20", "{listed}");
    assert_eq!(
        rules[0]["digest"].as_str().unwrap_or_default(),
        image.id.to_string(),
        "the digest is recorded, exactly as the dialog's own rules record it: {listed}"
    );

    // And the policy the **next** request is judged with really allows it: a container of that image
    // is no longer refused for this workspace.
    let view = workspaces.find(&ws.id).expect("the workspace as the policy sees it");
    assert!(
        view.allow.allows(hub.container_images(), &image).expect("the allow list resolves"),
        "the image this workspace created is allowed in it"
    );

    // Re-allowing a moved tag re-resolves it rather than adding a second rule (`AllowList::add`'s own
    // rule, which the dialog follows too).
    workspaces.allow_image(&ws.id, "alpine:3.20").expect("allowed again");
    let listed = the_workspace(&app, &ws.id).await;
    assert_eq!(listed["allowed_images"].as_array().expect("the rules").len(), 1, "{listed}");

    // A workspace that is **not** an image administrator can still be told; the write itself does not
    // consult the switch — every door that reaches it was judged by the policy first, and this is the
    // store's own answer for a name it does not hold.
    let refused = workspaces.allow_image(&ws.id, "not-a-real-registry.example/nope:1").unwrap_err();
    assert!(!refused.is_empty(), "a rule the store cannot resolve is refused with a sentence");
    let listed = the_workspace(&app, &ws.id).await;
    assert_eq!(listed["allowed_images"].as_array().expect("the rules").len(), 1, "and nothing was written");
}

/// The full-access switch through the API (`specs/full-access-specs.md` §1.1, §1.3, §4, §8): two
/// words on disk, a boolean accepted on the wire, a typo refused **by name**, every sandbox switch
/// superseded while it is on, a **409** for a write that would turn one of them on, and the stored
/// values left alone so turning it off gives the operator their configuration back.
#[tokio::test]
async fn the_full_access_switch_supersedes_the_sandbox_switches_and_refuses_contradictions() {
    let dir = temp_db("full-access-switch");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let app = router(hub.clone());
    let (_, created) = goal_api(
        &app,
        goal_post(
            "/api/workspaces",
            serde_json::json!({ "name": "danger", "path": dir.join("danger").to_string_lossy(), "create": true }),
        ),
    )
    .await;
    let id = created["workspace"]["id"].as_str().expect("an id").to_string();

    // A new workspace is sandboxed, and the list the sidebar holds says so with no second request.
    assert_eq!(the_workspace(&app, &id).await["full_access"], serde_json::json!("disabled"));

    // Every switch on first, so "supersede" has something to supersede.
    for field in ["desktop", "gpu", "vm", "containers", "image_admin"] {
        let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ field: true }))).await;
        assert_eq!(status, StatusCode::OK, "{field}: {body}");
    }

    // A word nobody knows is refused by name, and nothing is written: a typo that silently disabled the
    // sandbox is the one failure this field cannot have.
    let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "full_access": "yes" }))).await;
    assert_eq!(status, StatusCode::OK, "a typo is a malformed body, not a conflict: {body}");
    assert_eq!(body["status"], serde_json::json!("error"), "{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("not a full-access value"),
        "the refusal names the value it refused: {body}"
    );
    assert_eq!(the_workspace(&app, &id).await["full_access"], serde_json::json!("disabled"), "nothing was written");

    // A boolean is accepted for symmetry with the other switches, and the record stores the **word**.
    let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "full_access": true }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["full_access"], serde_json::json!("enabled"), "{body}");
    assert_eq!(body["desktop"], serde_json::json!(true), "the stored switch is untouched: {body}");
    assert_eq!(body["desktop_effective"], serde_json::json!(false), "but it means nothing while full access is on: {body}");
    assert_eq!(body["containers_effective"], serde_json::json!(false), "{body}");
    assert_eq!(body["image_admin_effective"], serde_json::json!(false), "{body}");
    let stored = hub.get_workspace(&id).expect("the record");
    assert_eq!(stored.full_access, harness_database::FULL_ACCESS_ENABLED, "the file holds the word");
    assert!(stored.desktop && stored.gpu && stored.vm && stored.containers && stored.image_admin, "{stored:?}");

    // Turning one of them **on** while full access is on is a 409 with the sentence naming the
    // conflict, and the stored value does not move.
    let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "containers": true }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let said = body["error"].as_str().unwrap_or_default();
    assert!(said.contains("danger") && said.contains("has full access") && said.contains("turn full access off first"), "{body}");

    // Turning it off gives every switch back, exactly as the operator left it.
    let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "full_access": "disabled" }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["full_access"], serde_json::json!("disabled"), "{body}");
    assert_eq!(body["containers_effective"], serde_json::json!(true), "the configuration comes back: {body}");
    assert_eq!(body["desktop_effective"], serde_json::json!(true), "{body}");

    // And the same write can both end full access and turn a switch on, because the resulting state
    // is not contradictory.
    let (status, body) = goal_api(&app, goal_patch(&format!("/api/workspaces/{id}"), serde_json::json!({ "full_access": "disabled", "containers": true }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["containers_effective"], serde_json::json!(true), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The reserved admin workspace is the operator's own `docker` door: it can never have full access
/// (`specs/full-access-specs.md` §1.4).
#[tokio::test]
async fn full_access_is_refused_on_the_reserved_admin_workspace() {
    let hub = hub_with_containers("full-access-admin");
    let app = router(hub.clone());
    hub.ensure_admin_workspace().expect("the reserved workspace");
    let admin = hub.admin_workspace().expect("the reserved workspace");

    let (status, body) = goal_api(
        &app,
        goal_patch(&format!("/api/workspaces/{}", admin.id), serde_json::json!({ "full_access": "enabled" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("harness-admin"), "{body}");
    assert_eq!(
        hub.admin_workspace().expect("the reserved workspace").full_access,
        harness_database::FULL_ACCESS_DISABLED,
        "and nothing was written"
    );
}

/// The surfaces that only exist because of the sandbox refuse a full-access workspace, with the
/// sentence from §1.3 (`specs/full-access-specs.md` §2.4, §2.6, §2.7, §8).
#[tokio::test]
async fn the_desktop_machine_and_container_surfaces_refuse_a_full_access_workspace() {
    let hub = hub_with_containers("full-access-surfaces");
    let app = router(hub.clone());
    let path = temp_db("full-access-surfaces-ws");
    let ws = hub.create_workspace("danger", &path.to_string_lossy()).expect("a workspace");
    let session = hub.create_session(&ws.id, "chat").expect("a session").id;
    // The same workspace, sandboxed and with every surface switched on first: each answers normally,
    // which is the half that proves the refusals below are the **mode** rather than a switch nobody set.
    hub.configure_workspace(
        &ws.id,
        WorkspaceSettings {
            desktop: Some(true),
            vm: Some(true),
            containers: Some(true),
            ..WorkspaceSettings::default()
        },
    )
    .expect("the sandbox switches on");
    let (status, body) = question_api(&app, goal_get(&format!("/api/vms?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "a sandboxed workspace reaches the machine surface: {body}");
    let (status, body) = question_api(&app, goal_get(&format!("/api/desktop?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["available"], serde_json::json!(true), "and its screen is offered: {body}");

    hub.configure_workspace(
        &ws.id,
        WorkspaceSettings { full_access: Some(serde_json::json!("enabled")), ..WorkspaceSettings::default() },
    )
    .expect("full access on");

    // The machines: a 409 with the sentence.
    let (status, body) = question_api(&app, goal_get(&format!("/api/vms?session_id={session}"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap_or_default().contains("has full access"), "{body}");
    // …and the same for the catalogue and the disk side.
    for uri in ["/api/vm-images", "/api/vm-recipes"] {
        let (status, body) = question_api(&app, goal_get(&format!("{uri}?session_id={session}"))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {body}");
        assert!(body["error"].as_str().unwrap_or_default().contains("has full access"), "{uri}: {body}");
    }

    // The screen: no session screen exists, and the status says which mode took it away.
    let (status, body) = question_api(&app, goal_get(&format!("/api/desktop?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["available"], serde_json::json!(false), "{body}");
    assert!(body["reason"].as_str().unwrap_or_default().contains("has full access"), "{body}");
    let (status, body) = question_api(&app, goal_post("/api/desktop", serde_json::json!({ "session_id": session }))).await;
    assert!(body.to_string().contains("has full access"), "starting it is refused too: {status} {body}");

    // The containers: the same sentence, through the policy that guards every container route.
    let (status, body) = question_api(&app, goal_get(&format!("/api/containers?session_id={session}"))).await;
    assert!(body.to_string().contains("has full access"), "{status} {body}");

    // The GPU: a bigger answer than any class list — the host's own classes rather than the
    // deployment's ceiling, because the class mechanism is the wrapper's and there is no wrapper
    // (`specs/full-access-specs.md` §2.5). `available` is the host's answer, so it is not asserted;
    // what is asserted is that the mode is not read as "the switch is off".
    let (status, body) = question_api(&app, goal_get(&format!("/api/gpu?session_id={session}"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["full_access"], serde_json::json!(true), "{body}");
    assert_eq!(body["classes"], serde_json::json!("render,nvidia,kfd"), "{body}");
    assert!(
        !body["reason"].as_str().unwrap_or_default().contains("switched off"),
        "the mode is not the switch: {body}"
    );
}
