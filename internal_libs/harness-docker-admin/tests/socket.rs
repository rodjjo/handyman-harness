//! The workspace surface, served for real: a unix socket, raw HTTP/1.1 over it, and the answers the
//! `docker` client would read.
//!
//! Everything here is the real stack — `axum` on a `UnixListener`, the real policy, the real manager over
//! a store with a real image in it — because the parts that can only fail together (the socket, the
//! router, the JSON shapes, the refusals) are exactly the parts a unit test would stub.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use harness_docker_admin::api::{router, Admin, Workspaces};
use harness_docker_admin::policy::{Surface, WorkspaceView};
use harness_docker_admin::serve::{serve_workspace_socket, socket_path};
use harness_docker_containers::{ContainerSpec, ContainerManager, Exit, Runtime, Spawned, WorkspaceRef};
use harness_docker_images::{AllowList, Digest, ImageConfig, ImageDocument, ImageStore, Layer, Platform};

/// A runtime that never runs anything: these tests are about the API's answers, and a container that
/// "started" is enough to be listed, inspected and removed.
struct NoRuntime;

impl Runtime for NoRuntime {
    fn exec_stream(
        &self,
        _spec: &ContainerSpec,
        _pid: u32,
        _command: &[String],
        _tty: bool,
        _env: &[String],
    ) -> Result<harness_docker_containers::ExecProcess, String> {
        Err("no command runs in this test".to_string())
    }

    /// A canned answer, so the **API shape** of an exec (the two-step handshake, the framed stream, the
    /// exit code) can be tested without a kernel. The kernel half is `harness-docker-containers`' own live
    /// tests, which run the real helper.
    fn exec(
        &self,
        _spec: &ContainerSpec,
        _pid: u32,
        command: &[String],
        env: &[String],
    ) -> Result<harness_docker_containers::ExecOutput, String> {
        let mut stderr = String::new();
        if command.join(" ").contains("complain") {
            stderr.push_str("a complaint\n");
        }
        Ok(harness_docker_containers::ExecOutput {
            stdout: format!("ran: {} with [{}]\n", command.join(" "), env.join(", ")),
            stderr,
            exit: harness_docker_containers::Exit::code(3),
        })
    }

    fn create(&self, _spec: &ContainerSpec) -> Result<(), String> {
        Ok(())
    }
    fn spawn(&self, _spec: &ContainerSpec) -> Result<Spawned, String> {
        Ok(Spawned { pid: std::process::id(), init_pid: std::process::id(), tap: None, stdio: None })
    }
    fn signal(&self, _spec: &ContainerSpec, _pid: u32, _signal: i32) -> Result<(), String> {
        Ok(())
    }
    fn wait(&self, _spec: &ContainerSpec, _pid: u32, _timeout: Option<Duration>) -> Result<Option<Exit>, String> {
        // **Never** exits, deliberately: a container that ended the moment it started is not what these
        // tests are about, and a fixture that answers instantly makes the API's own wait task flip the
        // state to `exited` between two requests — which is a race in the fixture, not in the product
        // (it showed up as `State.Running == false` a request after `ps` had said `running`). A real
        // runtime answers `None` until the process ends, and so does this one.
        Ok(None)
    }
    fn archive_out(&self, spec: &ContainerSpec, _pid: Option<u32>, path: &str) -> Result<Vec<u8>, String> {
        harness_docker_containers::archive::pack(&spec.plan.bundle.join("rootfs"), path)
    }

    fn archive_in(&self, spec: &ContainerSpec, _pid: Option<u32>, path: &str, archive: &[u8]) -> Result<(), String> {
        harness_docker_containers::archive::unpack(&spec.plan.bundle.join("rootfs"), path, archive)
    }

    fn archive_stat(
        &self,
        spec: &ContainerSpec,
        _pid: Option<u32>,
        path: &str,
    ) -> Result<harness_docker_containers::archive::PathStat, String> {
        harness_docker_containers::archive::stat(&spec.plan.bundle.join("rootfs"), path)
    }

    fn destroy(&self, _spec: &ContainerSpec) -> Result<(), String> {
        Ok(())
    }
}

/// One workspace, as the deployment would supply it.
struct OneWorkspace {
    view: WorkspaceView,
}

impl Workspaces for OneWorkspace {
    fn find(&self, id_or_name: &str) -> Option<WorkspaceView> {
        (id_or_name == self.view.reference.id || id_or_name == "dev").then(|| self.view.clone())
    }

    fn all(&self) -> Vec<WorkspaceView> {
        vec![self.view.clone()]
    }
}

/// A workspace whose allow list the server can **change**, the way a deployment's own store does:
/// `allow_image` records the rule and `find` answers what is there now, so a *later* request is judged
/// with it. (The other stubs answer a frozen view, which is what a policy test wants and exactly what
/// "the image is allowed for the workspace that made it" cannot be proved with.)
struct MutableWorkspace {
    view: WorkspaceView,
    rules: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Workspaces for MutableWorkspace {
    fn find(&self, id_or_name: &str) -> Option<WorkspaceView> {
        if id_or_name != self.view.reference.id && id_or_name != "dev" {
            return None;
        }
        let mut view = self.view.clone();
        for rule in self.rules.lock().expect("the rules").iter() {
            if !view.allow.rules.iter().any(|existing| &existing.rule == rule) {
                // No recorded digest: the store resolves the reference when the list is read, which is
                // what `AllowList::resolve` is for.
                view.allow.rules.push(harness_docker_images::AllowRule { rule: rule.clone(), digest: None });
            }
        }
        Some(view)
    }

    fn all(&self) -> Vec<WorkspaceView> {
        vec![self.find(&self.view.reference.id).expect("the one workspace")]
    }

    fn allow_image(&self, _workspace: &str, rule: &str) -> Result<(), String> {
        self.rules.lock().expect("the rules").push(rule.to_string());
        Ok(())
    }
}

/// Two workspaces on the **admin surface**: the reserved one a client that names none gets, and an
/// ordinary one a header names. The bind exception keys on the reserved workspace's **id** — not on the
/// surface and not on the port — so an ordinary workspace's container cannot leave its own root even when
/// the operator's port is the one asking (`specs/feature-sandboxed-containers.md` §7.3).
struct ReservedAndOrdinary {
    reserved: WorkspaceView,
    ordinary: WorkspaceView,
}

impl Workspaces for ReservedAndOrdinary {
    fn find(&self, id_or_name: &str) -> Option<WorkspaceView> {
        [&self.reserved, &self.ordinary]
            .into_iter()
            .find(|view| view.reference.id == id_or_name)
            .cloned()
    }

    fn all(&self) -> Vec<WorkspaceView> {
        vec![self.reserved.clone(), self.ordinary.clone()]
    }

    fn admin_default(&self) -> Option<WorkspaceView> {
        Some(self.reserved.clone())
    }
}

fn scratch(tag: &str) -> PathBuf {
    harness_docker_testkit::tidy("harness-docker-admin-");
    let dir = std::env::temp_dir().join(format!("harness-docker-admin-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

/// An image in the store with one tiny layer, tagged `alpine:3.20`.
fn an_image(store: &ImageStore) -> ImageDocument {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "etc/motd", &b"hello"[..]).expect("a tar entry");
    let tar = builder.into_inner().expect("the archive");
    let layer = store.put_blob_bytes(&tar).expect("the layer");
    // A **real** configuration, not a placeholder: `docker commit` (and a build) reads the image's own
    // configuration back to inherit it, so a fixture whose blob is not JSON could not be committed from.
    let config = serde_json::to_vec(&serde_json::json!({
        "architecture": harness_docker_images::oci_architecture(),
        "os": "linux",
        "config": { "Entrypoint": ["/bin/sh"], "Env": ["PATH=/bin"], "StopSignal": "SIGINT" },
        "rootfs": { "type": "layers", "diff_ids": [Digest::of_bytes(&tar).to_string()] },
    }))
    .expect("the configuration");
    let mut image = ImageDocument::new(
        Digest::of_bytes(b"a manifest"),
        "application/vnd.oci.image.manifest.v1+json",
        Platform::host(),
        store.put_blob_bytes(&config).expect("the config"),
        harness_docker_images::parse_oci_config(&config).expect("the configuration parses").0,
        vec![Layer { digest: layer, size: tar.len() as u64, media_type: "application/vnd.oci.image.layer.v1.tar".to_string() }],
        "docker.io",
    );
    image.add_ref(harness_docker_images::ImageRef::parse("alpine:3.20").expect("a reference"));
    store.put_image(&image).expect("the image");
    image
}

/// A second image the workspace's allow list does **not** name, for the refusals a policy makes.
fn an_unallowed_image(store: &ImageStore) -> ImageDocument {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "etc/other", &b"other"[..]).expect("a tar entry");
    let tar = builder.into_inner().expect("the archive");
    let layer = store.put_blob_bytes(&tar).expect("the layer");
    let config = store.put_blob_bytes(b"another config").expect("the config");
    let mut image = ImageDocument::new(
        Digest::of_bytes(b"another manifest"),
        "application/vnd.oci.image.manifest.v1+json",
        Platform::host(),
        config,
        ImageConfig::default(),
        vec![Layer {
            digest: layer,
            size: tar.len() as u64,
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        }],
        "docker.io",
    );
    image.add_ref(harness_docker_images::ImageRef::parse("ubuntu:24.04").expect("a reference"));
    store.put_image(&image).expect("the image");
    image
}

/// The whole stack: a store with one image, a manager, one workspace that may use it, and the socket
/// serving the router.
struct Harness {
    _root: PathBuf,
    image: ImageDocument,
    socket: PathBuf,
}

async fn a_server(tag: &str, enabled: bool) -> Harness {
    a_server_with(tag, enabled, false).await
}

/// The same, with the workspace's **image administrator** switch set the way a test needs it.
async fn a_server_with(tag: &str, enabled: bool, image_admin: bool) -> Harness {
    a_server_with_buildkit(tag, enabled, image_admin, None).await
}

/// The same server, with a workspace whose allow list the server can **change** — the fixture for
/// "an image this workspace created is allowed for it". The recorded rules come back with the harness.
async fn a_mutable_server(tag: &str, enabled: bool, image_admin: bool) -> (Harness, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let root = scratch(tag);
    let store = ImageStore::new(root.join("container-images"));
    let image = an_image(&store);
    let manager = Arc::new(ContainerManager::new(root.join("runtime/containers"), store.clone(), Arc::new(NoRuntime)));
    let workspace_root = root.join("workspace");
    std::fs::create_dir_all(&workspace_root).expect("the workspace");
    let view = WorkspaceView {
        reference: WorkspaceRef { id: "ws-1".to_string(), root: workspace_root },
        enabled,
        image_admin,
        allow: AllowList::new(),
    };
    let rules = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let admin = Admin::new(
        manager,
        Arc::new(MutableWorkspace { view, rules: std::sync::Arc::clone(&rules) }),
        Surface::Workspace,
        Some("ws-1".to_string()),
    );
    let socket = socket_path(&root.join("runtime/containers"), "ws-1");
    let socket_for_task = socket.clone();
    tokio::spawn(async move {
        let _ = serve_workspace_socket(&socket_for_task, router(Arc::new(admin))).await;
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (Harness { _root: root, image, socket }, rules)
}

/// BuildKit standing where a real workspace's rootless daemon stands: the supervisor is a stub, but the
/// **router's** BuildKit wiring — `/_ping`'s `Builder-Version`, the `/grpc` and `/session` routes, and
/// the supervisor call they make before any upgrade — is the production one.
struct StubBuildKit;

impl harness_docker_build::buildkit::BuildKitSupervisor for StubBuildKit {
    fn start_workspace(
        &self,
        workspace: &Path,
        _bridge: Option<&harness_docker_build::buildkit::BuildKitBridge>,
    ) -> Result<harness_docker_build::buildkit::BuildKitEndpoint, String> {
        let key = workspace.file_name().and_then(|name| name.to_str()).unwrap_or("ws-1").to_string();
        let socket = workspace.join("buildkit/buildkitd.sock");
        Ok(harness_docker_build::buildkit::BuildKitEndpoint {
            endpoint: format!("unix://{}", socket.display()),
            builder_name: format!("harness-{key}"),
            buildx_create_command: format!(
                "docker buildx create --name harness-{key} --driver remote --driver-opt default-load=true unix://{}",
                socket.display()
            ),
            state_dir: workspace.join("buildkit"),
            log_path: workspace.join("buildkit/buildkitd.log"),
            socket_path: socket,
            store_bridge: true,
            workspace_key: key,
        })
    }

    fn stop_workspace(&self, _workspace: &Path) -> Result<bool, String> {
        Ok(false)
    }

    fn remove_workspace(&self, _workspace: &Path) -> Result<bool, String> {
        Ok(false)
    }
}

/// The same stack, with a BuildKit supervisor standing in for the workspace's rootless daemon.
async fn a_server_with_buildkit(
    tag: &str,
    enabled: bool,
    image_admin: bool,
    buildkit: Option<Arc<dyn harness_docker_build::buildkit::BuildKitSupervisor>>,
) -> Harness {
    let root = scratch(tag);
    let store = ImageStore::new(root.join("container-images"));
    let image = an_image(&store);
    // The **production** network, so a published port is the real workspace table (§13.8): a create with
    // `-p` reserves a number there, and a duplicate is refused naming the container that holds it.
    let hub = harness_vm_network::engine::NetworkHub::new(harness_vm_network::engine::NetworkSettings {
        resolvers: Vec::new(),
        ..harness_vm_network::engine::NetworkSettings::default()
    });
    let manager = Arc::new(
        ContainerManager::new(root.join("runtime/containers"), store.clone(), Arc::new(NoRuntime)).with_network(
            Arc::new(harness_docker_network::HubNetwork::new(hub)),
        ),
    );
    let workspace_root = root.join("workspace");
    std::fs::create_dir_all(&workspace_root).expect("the workspace");
    let mut allow = AllowList::new();
    // The digest rule is what the operator's dialog writes, and it needs no store lookup: the workspace
    // may run exactly these bytes.
    allow.add(&store, &image.id.to_string()).expect("the rule");
    let view = WorkspaceView {
        reference: WorkspaceRef { id: "ws-1".to_string(), root: workspace_root },
        enabled,
        image_admin,
        allow,
    };
    let admin = Admin::new(
        manager,
        Arc::new(OneWorkspace { view }),
        Surface::Workspace,
        Some("ws-1".to_string()),
    );
    let admin = match buildkit {
        Some(supervisor) => admin.with_buildkit(supervisor, true),
        None => admin,
    };
    let admin = Arc::new(admin);
    let socket = socket_path(&root.join("runtime/containers"), "ws-1");
    let socket_for_task = socket.clone();
    let app = router(admin);
    tokio::spawn(async move {
        let _ = serve_workspace_socket(&socket_for_task, app).await;
    });
    // The socket appears when the listener binds; a client should not race it.
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Harness { _root: root, image, socket }
}

/// One HTTP/1.1 request whose body is **bytes** (an archive), answering `(status, head, body)` — the
/// body stays bytes, because an export is a tar and a text round trip would mangle it.
async fn request_bytes(socket: &Path, method: &str, target: &str, body: &[u8], headers: &[(&str, &str)]) -> (u16, String, Vec<u8>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::UnixStream::connect(socket).await.expect("the socket");
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nHost: harness\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    let mut raw = request.into_bytes();
    raw.extend_from_slice(body);
    stream.write_all(&raw).await.expect("the write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("the read");
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(response.len());
    let head = String::from_utf8_lossy(&response[..split]).into_owned();
    // An archive answer carries a length rather than a chunked stream, which is what makes everything
    // after the blank line the body as it stands; chunked framing would be part of the bytes.
    assert!(
        !head.to_ascii_lowercase().contains("transfer-encoding: chunked"),
        "the answer must carry a length, not chunked framing: {head}"
    );
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    // Past the blank line that ends the head — `split` is where it starts, not where it ends.
    (status, head, response[(split + 4).min(response.len())..].to_vec())
}

/// A `docker save` archive of one image, in the shape the real command writes: `manifest.json`, the
/// configuration and one `<layer-id>/layer.tar` (the legacy layout, whose layer path names the layer id
/// rather than the tar's digest — so the configuration's `rootfs.diff_ids` is the check on import).
fn an_archive(tag: &str) -> (Vec<u8>, Vec<u8>) {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(11);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "etc/archive", &b"from a file"[..]).expect("a tar entry");
    let layer = builder.into_inner().expect("the layer tar");
    let layer_digest = Digest::of_bytes(&layer);
    let config = serde_json::to_vec(&serde_json::json!({
        "architecture": harness_docker_images::oci_architecture(),
        "os": "linux",
        "config": { "Cmd": ["/bin/echo", "loaded"] },
        "rootfs": { "type": "layers", "diff_ids": [layer_digest.to_string()] },
    }))
    .expect("the configuration");
    let config_name = format!("{}.json", Digest::of_bytes(&config).hex());
    let manifest = serde_json::to_vec(&serde_json::json!([{
        "Config": config_name,
        "RepoTags": [tag],
        "Layers": ["1111aaaa/layer.tar"],
    }]))
    .expect("manifest.json");
    let mut builder = tar::Builder::new(Vec::new());
    let files: [(&str, &[u8]); 3] =
        [(&config_name, &config), ("1111aaaa/layer.tar", &layer), ("manifest.json", &manifest)];
    for (name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, bytes).expect("an archive entry");
    }
    (builder.into_inner().expect("the archive"), layer)
}

/// One HTTP/1.1 request over the unix socket, answering `(status, body)`.
async fn request(socket: &Path, method: &str, target: &str, body: Option<&str>, headers: &[(&str, &str)]) -> (u16, String) {
    let (status, _head, body) = request_answer(socket, method, target, body, headers).await;
    (status, body)
}

/// One request over the socket, answering the status, the body **and** the response headers — the
/// version negotiation lives in the headers, so a test that only reads the body cannot see it.
async fn request_headers(
    socket: &Path,
    method: &str,
    target: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (u16, String, String) {
    let (status, head, body) = request_answer(socket, method, target, body, headers).await;
    (status, head, body)
}

async fn request_answer(
    socket: &Path,
    method: &str,
    target: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::UnixStream::connect(socket).await.expect("the socket");
    let body = body.unwrap_or("");
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nHost: harness\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        request.push_str("Content-Type: application/json\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).await.expect("the write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("the read");
    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

#[tokio::test]
async fn a_buildx_builder_container_is_answered_with_the_flag_free_build() {
    // **Why buildx is here — measured:** buildx picks its driver from `/_ping`'s `Builder-Version`. A
    // daemon that answers `1` (BuildKit off, or a build) or a builder the operator selected gets the
    // `docker-container` driver, which pulls its own builder image and boots a **privileged** builder
    // container through the Docker API. That container can never run here, so the answer names the
    // builder that was booted, how to clear it, and the flag-free `docker build` that needs no builder —
    // instead of a bare *"no container 'buildx_buildkit_…' is in this workspace"*.
    let harness = a_server_with("buildx-builder", true, true).await;

    // The pull buildx performs first: refused with the sentence, so the ~90 MB is never fetched. The
    // pull names no builder, so this is the unnamed form.
    let (status, body) = request(
        &harness.socket,
        "POST",
        "/images/create?fromImage=moby/buildkit&tag=buildx-stable-1",
        Some(""),
        &[],
    )
    .await;
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("buildx *builder container*"), "{body}");
    assert!(body.contains("Builder-Version: 2"), "it names the flag-free path: {body}");
    assert!(body.contains("docker buildx rm <name>"), "and how to remove a builder it created: {body}");
    assert!(
        body.contains("run docker context rm <context>"),
        "and that a context's own builder is removed by removing the context: {body}"
    );
    assert!(
        !body.contains("DOCKER_BUILDKIT=0"),
        "the legacy engine is not the way forward here: {body}"
    );

    // The inspect that starts the boot, and the create that would follow, name the builder buildx put in
    // the container name — that is the name the operator has to clear.
    let (status, body) = request(&harness.socket, "GET", "/containers/buildx_buildkit_probe0/json", None, &[]).await;
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("the buildx builder 'probe'"), "the builder is named: {body}");

    let (status, body) = request(
        &harness.socket,
        "POST",
        "/containers/create?name=buildx_buildkit_probe0",
        Some(&serde_json::json!({ "Image": "alpine:3.20" }).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("docker buildx rm probe"), "it names the builder to remove: {body}");

    // An ordinary container is untouched: the sentence is about buildx's own builder, not about the
    // containers the operator asked for.
    let (status, body) = request(
        &harness.socket,
        "POST",
        "/containers/create?name=ordinary",
        Some(&serde_json::json!({ "Image": "alpine:3.20" }).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, 201, "{body}");
}

#[tokio::test]
async fn the_ping_declares_the_builder_the_supervisor_serves() {
    // `Builder-Version` is the whole negotiation: `2` tells a plain `docker build` to speak BuildKit,
    // which it does by opening `/grpc` (and, when it needs to send the context or credentials, a
    // `/session` the daemon dials back into). Both are real here — the router proxies them to the
    // workspace's own rootless `buildkitd` (`specs/buildkit-support.md` §4).
    let harness = a_server_with_buildkit("ping-builder", true, true, Some(Arc::new(StubBuildKit))).await;
    let (status, head, _body) = request_bytes(&harness.socket, "GET", "/_ping", &[], &[]).await;
    assert_eq!(status, 200, "{head}");
    assert!(head.to_ascii_lowercase().contains("api-version: 1.43"), "{head}");
    assert!(head.to_ascii_lowercase().contains("builder-version: 2"), "{head}");

    // With no `Upgrade: h2c` the handler cannot hijack, and it says so rather than 101-then-hang. The
    // point of this answer is *which* handler ran: it is the BuildKit one, past the supervisor, not the
    // "turned off" refusal — so the daemon a workspace gets is the one the supervisor started.
    let (status, body) = request(&harness.socket, "POST", "/grpc", Some(""), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("Upgrade: h2c"), "{body}");
    let (status, body) = request(&harness.socket, "POST", "/session", Some(""), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("Upgrade: h2c"), "{body}");
}

#[tokio::test]
async fn without_a_buildkit_supervisor_the_ping_stays_legacy_and_grpc_says_why() {
    // `--no-buildkit`: advertising `Builder-Version: 2` would send every plain `docker build` into a
    // protocol this deployment does not serve, so the ping stays `1` — buildx then falls back to the
    // builder container this harness refuses — and the BuildKit routes say to turn BuildKit back on.
    let harness = a_server_with("ping-legacy", true, true).await;
    let (status, head, _body) = request_bytes(&harness.socket, "GET", "/_ping", &[], &[]).await;
    assert_eq!(status, 200, "{head}");
    assert!(head.to_ascii_lowercase().contains("builder-version: 1"), "{head}");

    let (status, body) = request(&harness.socket, "POST", "/grpc", Some(""), &[]).await;
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("BuildKit is turned off"), "{body}");
    assert!(body.contains("--buildkit"), "it names the switch to turn back on: {body}");
    assert!(!body.contains("DOCKER_BUILDKIT=0"), "the legacy engine is not the way forward: {body}");
}

/// `-v` from the client: a **path inside the workspace** is mounted where the caller asked, a path
/// outside it is refused by name, a bare name stays a named volume, and every malformed form says what is
/// wrong (`specs/feature-sandboxed-containers.md` §7.3).
/// A workspace socket served on the **admin** surface by a deployment with a reserved workspace and an
/// ordinary one. The manager, store and image are the same fixtures every other test here uses.
async fn a_reserved_admin_server(tag: &str) -> Harness {
    let root = scratch(tag);
    let store = ImageStore::new(root.join("container-images"));
    let image = an_image(&store);
    let hub = harness_vm_network::engine::NetworkHub::new(harness_vm_network::engine::NetworkSettings {
        resolvers: Vec::new(),
        ..harness_vm_network::engine::NetworkSettings::default()
    });
    let manager = Arc::new(
        ContainerManager::new(root.join("runtime/containers"), store.clone(), Arc::new(NoRuntime))
            .with_network(Arc::new(harness_docker_network::HubNetwork::new(hub))),
    );
    let mut allow = AllowList::new();
    allow.add(&store, &image.id.to_string()).expect("the rule");
    let reserved_root = root.join("admin-workspace");
    let ordinary_root = root.join("workspace");
    std::fs::create_dir_all(&reserved_root).expect("the reserved workspace");
    std::fs::create_dir_all(&ordinary_root).expect("the ordinary workspace");
    let view = |id: &str, path: &Path| WorkspaceView {
        reference: WorkspaceRef { id: id.to_string(), root: path.to_path_buf() },
        enabled: true,
        image_admin: true,
        allow: allow.clone(),
    };
    let admin = Arc::new(
        Admin::new(
            manager,
            Arc::new(ReservedAndOrdinary {
                reserved: view("ws-admin", &reserved_root),
                ordinary: view("ws-1", &ordinary_root),
            }),
            Surface::Admin,
            None,
        ),
    );
    let socket = socket_path(&root.join("runtime/containers"), "ws-1");
    let socket_for_task = socket.clone();
    let app = router(admin);
    tokio::spawn(async move {
        let _ = serve_workspace_socket(&socket_for_task, app).await;
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Harness { _root: root, image, socket }
}

#[tokio::test]
async fn the_operator_port_may_bind_any_host_path_and_refuses_the_workspace_header() {
    // The **surface** is what decides: the operator's port is the operator, so a bind may name any host
    // path — and it always acts in its reserved admin workspace, because the `x-harness-workspace` header
    // is refused by name rather than read. A workspace socket is the workspace, and there the same bind is
    // refused (the tests above, on that surface, are the other half of this rule).
    let harness = a_reserved_admin_server("bind-scope").await;
    let body = serde_json::json!({
        "Image": "alpine:3.20",
        "HostConfig": { "Binds": ["/etc:/host-etc"] },
    })
    .to_string();

    let (status, answer) = request(&harness.socket, "POST", "/containers/create?name=operator", Some(&body), &[]).await;
    assert_eq!(status, 201, "the operator's port may mount anywhere: {answer}");
    let id = serde_json::from_str::<serde_json::Value>(&answer).expect("the answer")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let config = std::fs::read_dir(harness._root.join("runtime/containers"))
        .expect("the runtime directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(&id).join("config.json"))
        .find(|path| path.is_file())
        .expect("the spec");
    let spec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config).expect("the spec")).expect("JSON");
    let host_etc = spec["mounts"]
        .as_array()
        .expect("mounts")
        .iter()
        .find(|mount| mount["destination"] == "/host-etc")
        .expect("the bind is in the spec");
    assert_eq!(host_etc["source"], "/etc", "it really is the host's /etc");

    // A client that names a workspace is told the header is not read any more — it cannot work where it
    // matters (buildx's own client never forwards it), and a workspace is reached through its socket.
    let (status, answer) = request(
        &harness.socket,
        "POST",
        "/containers/create?name=named",
        Some(&body),
        &[("x-harness-workspace", "ws-1")],
    )
    .await;
    assert_eq!(status, 400, "{answer}");
    assert!(answer.contains("not read any more"), "{answer}");
    assert!(answer.contains("container socket"), "it says what works instead: {answer}");
}

#[tokio::test]
async fn a_volume_source_is_a_path_inside_the_workspace_or_a_named_volume() {
    let harness = a_server("volume-paths", true).await;
    let workspace_root = harness._root.join("workspace");
    std::fs::create_dir_all(workspace_root.join("project")).expect("the workspace");

    let create = |binds: &str| {
        let body = serde_json::json!({
            "Image": "alpine:3.20",
            "HostConfig": { "Binds": [binds] },
        })
        .to_string();
        body
    };

    // A relative path inside the workspace, and an absolute one: both are accepted, and each answer names
    // the container's id — the bundle is keyed by it.
    let runtime = harness._root.join("runtime/containers");
    let spec_of = |id: &str| -> serde_json::Value {
        let bundle = std::fs::read_dir(&runtime)
            .expect("the runtime directory")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().join(id).join("config.json"))
            .find(|path| path.is_file())
            .unwrap_or_else(|| panic!("no config.json for container {id} under {}", runtime.display()));
        serde_json::from_str(&std::fs::read_to_string(&bundle).expect("the spec")).expect("JSON")
    };
    let absolute_source = format!("{}:/project:ro", workspace_root.join("project").display());
    let mut ids = Vec::new();
    for (name, source) in [("relative", "./project:/project".to_string()), ("absolute", absolute_source)] {
        let body = create(&source);
        let target = format!("/containers/create?name={name}");
        let (status, answer) = request(&harness.socket, "POST", &target, Some(&body), &[]).await;
        assert_eq!(status, 201, "{source}: {answer}");
        let created: serde_json::Value = serde_json::from_str(&answer).expect("the create answer");
        ids.push(created["Id"].as_str().expect("an id").to_string());
    }
    let mounts = |id: &str| -> Vec<serde_json::Value> {
        spec_of(id)["mounts"].as_array().cloned().unwrap_or_default()
    };
    let (relative_id, absolute_id) = (ids[0].clone(), ids[1].clone());
    let project = workspace_root.join("project").canonicalize().expect("the workspace");
    let relative = mounts(&relative_id)
        .into_iter()
        .find(|mount| mount["destination"] == "/project")
        .expect("the relative bind is in the spec");
    assert_eq!(relative["type"], "bind");
    assert_eq!(relative["source"], project.to_string_lossy().as_ref());
    assert_eq!(relative["options"], serde_json::json!(["rbind", "rw"]));
    let absolute = mounts(&absolute_id)
        .into_iter()
        .find(|mount| mount["destination"] == "/project")
        .expect("the absolute bind is in the spec");
    assert_eq!(absolute["options"], serde_json::json!(["rbind", "ro"]));

    // A bare name is still a **named volume**: it becomes a mount from the workspace's volume store, not a
    // host path.
    let (status, body) = request(
        &harness.socket,
        "POST",
        "/containers/create?name=named",
        Some(&create("data:/data")),
        &[],
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let named_id = serde_json::from_str::<serde_json::Value>(&body).expect("the answer")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let named = mounts(&named_id)
        .into_iter()
        .find(|mount| mount["destination"] == "/data")
        .expect("the named volume is in the spec");
    assert!(
        named["source"].as_str().unwrap_or_default().ends_with("volumes/data"),
        "the source is the workspace's own volume store: {named}"
    );

    // Everything that cannot be honoured is refused **by name**, with the reason.
    for (binds, expected) in [
        ("/etc:/host-etc", "is not inside this workspace"),
        ("../escape:/x", "is not inside this workspace"),
        ("../../etc:/x", "is not inside this workspace"),
        ("bad$name:/x", "is not a volume name"),
        ("./project", "names no destination"),
        ("./project:relative", "destination"),
        ("./project:/x:nope", "is not a volume mode"),
    ] {
        let body = create(binds);
        let (status, body) = request(&harness.socket, "POST", "/containers/create?name=bad", Some(&body), &[]).await;
        assert_eq!(status, 403, "{binds}: {body}");
        assert!(body.contains(expected), "{binds}: expected {expected:?} in {body}");
    }

    // …and nothing was created outside the workspace by any of them.
    assert!(!harness._root.join("escape").exists(), "no escape directory was made");
}

#[tokio::test]
async fn the_workspace_socket_answers_the_docker_api_for_its_own_workspace() {
    let harness = a_server("api", true).await;

    // A client's first two calls: does this thing speak our protocol, and which version?
    let (status, body) = request(&harness.socket, "GET", "/_ping", None, &[]).await;
    assert_eq!((status, body.as_str()), (200, "OK"));
    let (status, body) = request(&harness.socket, "GET", "/version", None, &[]).await;
    assert_eq!(status, 200);
    assert!(body.contains("\"ApiVersion\""), "{body}");
    assert!(body.contains("\"MinAPIVersion\""), "the client decides on both: {body}");

    // The images a workspace may see are **filtered** to what its allow list names (requirement 12).
    let (status, body) = request(&harness.socket, "GET", "/images/json", None, &[]).await;
    assert_eq!(status, 200);
    assert!(body.contains("alpine:3.20"), "{body}");
    assert!(body.contains(&harness.image.id.to_string()), "and the digest a client runs by: {body}");

    // `docker run -d alpine:3.20 ...` is create + start.
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sleep", "30"], "Tty": false }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let created: serde_json::Value = serde_json::from_str(&body).expect("the create answer");
    let id = created["Id"].as_str().expect("an id").to_string();
    assert_eq!(id.len(), 64, "the id is one a client can abbreviate");
    let (status, body) = request(&harness.socket, "POST", &format!("/containers/{id}/start"), None, &[]).await;
    assert_eq!(status, 204, "{body}");

    // `docker ps`.
    let (status, body) = request(&harness.socket, "GET", "/containers/json", None, &[]).await;
    assert_eq!(status, 200);
    let listed: serde_json::Value = serde_json::from_str(&body).expect("the list");
    assert_eq!(listed.as_array().expect("a list").len(), 1);
    assert_eq!(listed[0]["Names"][0], "/web");
    assert_eq!(listed[0]["State"], "running");

    // `docker inspect`.
    let (status, body) = request(&harness.socket, "GET", &format!("/containers/{id}/json"), None, &[]).await;
    assert_eq!(status, 200);
    let inspected: serde_json::Value = serde_json::from_str(&body).expect("the inspect");
    assert_eq!(inspected["Name"], "/web");
    assert_eq!(inspected["State"]["Running"], true);
    // The image's `STOPSIGNAL` reached the container's record and is reported where Docker reports it.
    assert_eq!(inspected["Config"]["StopSignal"], "SIGINT");

    // `docker logs` — a container with nothing to say answers with a well-formed empty stream, not an error.
    let (status, _) = request(&harness.socket, "GET", &format!("/containers/{id}/logs?stdout=1&stderr=1"), None, &[]).await;
    assert_eq!(status, 200);

    // `docker rm -f`.
    let (status, body) = request(&harness.socket, "DELETE", &format!("/containers/{id}?force=1&v=1"), None, &[]).await;
    assert_eq!(status, 204, "{body}");
    let (_, body) = request(&harness.socket, "GET", "/containers/json", None, &[]).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&body).expect("the list").as_array().expect("a list").len(), 0);
}

#[tokio::test]
async fn an_attach_reads_the_container_s_own_output_and_names_what_a_write_needs() {
    let harness = a_server("attach", true).await;
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sh", "-c", "echo hi"], "Tty": false }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let bundle = harness
        ._root
        .join("runtime/containers")
        .join(harness_docker_containers::workspace_key("ws-1"))
        .join(&id);
    std::fs::write(bundle.join("log"), "from the container\n").expect("the log");

    // A client that does not upgrade reads what the container has said so far, in the framing it reads:
    // a stream byte (stdout), three padding bytes, the length, then the payload.
    let (status, head, body) = request_bytes(
        &harness.socket,
        "POST",
        &format!("/containers/{id}/attach?logs=1&stdout=1&stderr=1"),
        &[],
        &[],
    )
    .await;
    assert_eq!(status, 200, "{head}");
    assert!(head.to_ascii_lowercase().contains("vnd.docker.raw-stream"), "the framing is the client's: {head}");
    assert_eq!(&body[..1], &[1u8], "the stream number comes first");
    assert_eq!(&body[1..4], &[0, 0, 0], "then the padding");
    let length = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
    assert_eq!(&body[8..8 + length], b"from the container\n", "then the container's own bytes");

    // Asking for neither stream gets nothing, which is what was asked for.
    let (_, _, body) = request_bytes(
        &harness.socket,
        "POST",
        &format!("/containers/{id}/attach?logs=1&stdout=0&stderr=0"),
        &[],
        &[],
    )
    .await;
    assert!(body.is_empty(), "a client that asked for no stream got no stream");

    // Writing to a container that was **not** created with stdin is a sentence naming the create flag —
    // the old blanket "stdin is closed" is gone, because `docker run -i`/`-it` is served now.
    let (status, body) = request(
        &harness.socket,
        "POST",
        &format!("/containers/{id}/attach?stdin=1&stream=1&stdout=1&stderr=1"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("was not created with its stdin open"), "{body}");
    assert!(body.contains("docker exec -i"), "and it says what to do instead: {body}");

    // A stream still needs the upgrade the Docker client performs, which is the other sentence.
    let (status, body) = request(
        &harness.socket,
        "POST",
        &format!("/containers/{id}/attach?stream=1&stdout=1&stderr=1"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("Upgrade: tcp"), "the sentence names what the stream needs: {body}");
}

#[tokio::test]
async fn an_attach_may_write_stdin_when_the_container_was_created_with_it() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let harness = a_server("attach-stdin", true).await;
    // Exactly what `docker run -i` sends: `OpenStdin` is the field the policy and the record carry.
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sh", "-c", "cat"], "Tty": false, "OpenStdin": true }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();

    // The attach the CLI performs for `-i`: it upgrades, and it asks to write. A container created with
    // stdin is accepted rather than refused, and the connection becomes the stream the CLI reads.
    let mut stream = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    let head = format!(
        "POST /containers/{id}/attach?stream=1&stdin=1&stdout=1&stderr=1 HTTP/1.1\r\nHost: harness\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.expect("the attach request");
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while !answer.ends_with(b"\r\n\r\n") {
        assert_eq!(stream.read(&mut byte).await.expect("the answer"), 1, "the answer ended early");
        answer.push(byte[0]);
    }
    let answer = String::from_utf8_lossy(&answer).into_owned();
    assert!(answer.starts_with("HTTP/1.1 101"), "a container created with stdin accepts the write: {answer}");

    // The create recorded the flag, which is what `docker inspect` reads back and what a later attach of
    // the same container uses to decide again.
    let (status, body) = request(&harness.socket, "GET", &format!("/containers/{id}/json"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let inspect: serde_json::Value = serde_json::from_str(&body).expect("the inspect");
    assert_eq!(inspect["Config"]["OpenStdin"], serde_json::json!(true), "{body}");
}

#[tokio::test]
async fn an_attached_client_follows_the_container_until_it_ends() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let harness = a_server("attach-stream", true).await;
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sh", "-c", "echo one"], "Tty": false }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let bundle = harness
        ._root
        .join("runtime/containers")
        .join(harness_docker_containers::workspace_key("ws-1"))
        .join(&id);

    // The attach `docker run` performs: it upgrades, and it is asked for **before** the start.
    let mut stream = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    let head = format!(
        "POST /containers/{id}/attach?stream=1&stdout=1&stderr=1 HTTP/1.1\r\nHost: harness\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.expect("the attach request");
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while !answer.ends_with(b"\r\n\r\n") {
        assert_eq!(stream.read(&mut byte).await.expect("the answer"), 1, "the answer ended early");
        answer.push(byte[0]);
    }
    let answer = String::from_utf8_lossy(&answer).into_owned();
    assert!(answer.starts_with("HTTP/1.1 101"), "{answer}");
    assert!(answer.to_ascii_lowercase().contains("content-type: application/vnd.docker.raw-stream"), "{answer}");

    // Nothing is written while the container has not started, and the connection stays open — which is
    // what makes the attach-before-start order work at all.
    let quiet = tokio::time::timeout(Duration::from_millis(200), stream.read(&mut byte)).await;
    assert!(quiet.is_err(), "an attach on a container that has not started keeps waiting");

    // What the container writes is what the client reads, framed as stdout.
    std::fs::write(bundle.join("log"), "one\n").expect("the log");
    // Eight bytes of framing plus the four the container wrote ("one\n").
    let mut framed = vec![0u8; 12];
    stream.read_exact(&mut framed).await.expect("the output");
    assert_eq!(framed[0], 1, "stdout's stream number");
    assert_eq!(&framed[8..], b"one\n", "the container's own bytes");

    // What the container writes **just before it removes itself** still arrives: `--rm` deletes the whole
    // bundle the moment the container ends, and a reader that reopened the log would deliver nothing at
    // all — measured live, `docker run --rm` printed its container's output as an empty string.
    std::fs::write(bundle.join("log"), "one\ntwo\n").expect("the log");
    std::fs::remove_dir_all(&bundle).expect("the container removed itself, as `--rm` does");
    let mut framed = vec![0u8; 12];
    stream.read_exact(&mut framed).await.expect("the last words, after the bundle was unlinked");
    assert_eq!(&framed[8..], b"two\n", "the bytes written before the removal");

    // When the container ends the stream ends with it, which is what makes a non-detached `docker run`
    // return. The record is already gone (the removal above), which is how the reader learns it ended.
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
    assert!(ended.is_ok(), "the attach ended when the container did");
}

#[tokio::test]
async fn a_wait_placed_before_the_start_is_acknowledged_and_answers_the_exit_code() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let harness = a_server("wait", true).await;
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sh", "-c", "exit 7"], "Tty": false }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let bundle = harness
        ._root
        .join("runtime/containers")
        .join(harness_docker_containers::workspace_key("ws-1"))
        .join(&id);

    // `docker wait` asks about **now**, so a container that has only been created is answered at once.
    // The body is a stream (the answer is acknowledged before it is known), so the framing is read as it
    // comes rather than parsed as one JSON document.
    let mut immediate = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    let request = format!(
        "POST /containers/{id}/wait?condition=not-running HTTP/1.1\r\nHost: harness\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    immediate.write_all(request.as_bytes()).await.expect("the wait request");
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), immediate.read_to_end(&mut answer))
        .await
        .expect("a container that never ran answers at once")
        .expect("the answer");
    let answer = String::from_utf8_lossy(&answer).into_owned();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(
        answer.contains("\"StatusCode\":0"),
        "a container that never ran has no exit status of its own: {answer}"
    );

    // `docker run` asks for the **next exit**, and it does so *before* it starts the container. The
    // request must be acknowledged straight away — the client waits for the response head to know its
    // wait is registered — while the body carries the status only when there is one.
    let mut stream = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    let head = format!(
        "POST /containers/{id}/wait?condition=next-exit HTTP/1.1\r\nHost: harness\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.expect("the wait request");
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    let acknowledged = tokio::time::timeout(Duration::from_secs(5), async {
        while !answer.ends_with(b"\r\n\r\n") {
            assert_eq!(stream.read(&mut byte).await.expect("the answer"), 1, "the answer ended early");
            answer.push(byte[0]);
        }
    })
    .await;
    assert!(acknowledged.is_ok(), "the wait is acknowledged before the container ends");
    let answer = String::from_utf8_lossy(&answer).into_owned();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let quiet = tokio::time::timeout(Duration::from_millis(200), stream.read(&mut byte)).await;
    assert!(quiet.is_err(), "and the body waits for the exit");

    // The container ends (the fixture's runtime never reaps, so the record is what says so, exactly as a
    // stop or the start-up's own reaper would leave it) and the code arrives.
    let mut record = harness_docker_containers::ContainerRecord::read(&bundle).expect("the record");
    record.status = harness_docker_containers::Status::Exited;
    record.exit = Some(harness_docker_containers::Exit::code(7));
    record.write().expect("the record");
    let mut rest = Vec::new();
    let answered = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
    assert!(answered.is_ok(), "the body ends when the status is known");
    let rest = String::from_utf8_lossy(&rest).into_owned();
    assert!(rest.contains("\"StatusCode\":7"), "the run's own exit code: {rest}");
}

#[tokio::test]
async fn following_a_log_sends_the_backlog_and_then_what_the_container_writes() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let harness = a_server("logs-follow", true).await;
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sh", "-c", "echo one"], "Tty": false }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let bundle = harness
        ._root
        .join("runtime/containers")
        .join(harness_docker_containers::workspace_key("ws-1"))
        .join(&id);
    std::fs::write(bundle.join("log"), "already-there\nand-more\n").expect("the log");

    // `docker logs -f`: the answer is a stream, so the backlog arrives first and the connection stays
    // open. The query is read as it comes — this is a chunked response.
    let mut stream = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    // `Connection: close` so the end of the body is the end of the connection: the answer is chunked, and
    // a keep-alive connection would leave the test reading past the terminating chunk for ever.
    let request = format!(
        "GET /containers/{id}/logs?follow=1&stdout=1&stderr=1 HTTP/1.1\r\nHost: harness\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.expect("the follow request");

    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&seen).contains("already-there") && tokio::time::Instant::now() < deadline {
        let mut buffer = [0u8; 1024];
        let read = tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buffer))
            .await
            .expect("the backlog arrives")
            .expect("the read");
        assert_ne!(read, 0, "the stream ended before the backlog");
        seen.extend_from_slice(&buffer[..read]);
    }
    let seen_text = String::from_utf8_lossy(&seen).into_owned();
    assert!(seen_text.starts_with("HTTP/1.1 200"), "{seen_text}");
    assert!(seen_text.contains("already-there"), "the backlog is sent: {seen_text}");
    // Eight bytes of framing then the payload: stdout's stream number, the padding, the length.
    assert!(seen.contains(&1u8), "framed as stdout: {seen:?}");

    // What the container writes next arrives on the same connection...
    std::fs::write(bundle.join("log"), "already-there\nand-more\nwritten-later\n").expect("the log");
    let mut later = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&later).contains("written-later") && tokio::time::Instant::now() < deadline {
        let mut buffer = [0u8; 1024];
        let read = tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buffer))
            .await
            .expect("the follow keeps reading")
            .expect("the read");
        assert_ne!(read, 0, "the stream ended before the new output");
        later.extend_from_slice(&buffer[..read]);
    }
    assert!(String::from_utf8_lossy(&later).contains("written-later"), "and so does the new line");

    // ...and it ends when the container does, which is what makes `docker logs -f` return.
    let mut record = harness_docker_containers::ContainerRecord::read(&bundle).expect("the record");
    record.status = harness_docker_containers::Status::Exited;
    record.exit = Some(harness_docker_containers::Exit::code(0));
    record.write().expect("the record");
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
    assert!(ended.is_ok(), "the follow ended with the container");

    // `--tail N` follows from the **end** of what is already there rather than from the beginning, and a
    // container that has ended sends that tail and then closes the stream at once. The answer is chunked,
    // so it is read as it comes.
    let mut tailed = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    let request = format!(
        "GET /containers/{id}/logs?follow=1&tail=1&stdout=1&stderr=1 HTTP/1.1\r\nHost: harness\r\nConnection: close\r\n\r\n"
    );
    tailed.write_all(request.as_bytes()).await.expect("the tailed follow request");
    let mut body = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), tailed.read_to_end(&mut body))
        .await
        .expect("a container that has ended answers at once")
        .expect("the answer");
    let body = String::from_utf8_lossy(&body).into_owned();
    assert!(body.starts_with("HTTP/1.1 200"), "{body}");
    assert!(body.contains("written-later"), "the last line is there: {body}");
    assert!(!body.contains("already-there"), "and the lines before the tail are not: {body}");
}

#[tokio::test]
async fn a_published_port_is_a_workspace_reservation_the_client_can_read_back() {
    let harness = a_server("ports", true).await;
    // Exactly what `docker run -p 8080:80` sends: the binding and the declaration.
    let publishing = serde_json::json!({
        "Image": "alpine:3.20",
        "Cmd": ["sh"],
        "HostConfig": { "PortBindings": { "80/tcp": [{ "HostIp": "", "HostPort": "8080" }] } },
        "ExposedPorts": { "80/tcp": {} },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&publishing), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();

    // `docker port`: the container's port, and the **gateway** side a peer of the workspace dials.
    let (status, body) = request(&harness.socket, "GET", &format!("/containers/{id}/port"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let ports: serde_json::Value = serde_json::from_str(&body).expect("the ports");
    assert_eq!(ports["80/tcp"][0]["HostPort"], "8080", "{body}");
    assert_eq!(ports["80/tcp"][0]["HostIp"], "10.177.0.1", "the workspace's gateway, not the host: {body}");

    // `docker ps` carries the same mapping in its own shape.
    let (status, body) = request(&harness.socket, "GET", "/containers/json", None, &[]).await;
    assert_eq!(status, 200);
    let listed: serde_json::Value = serde_json::from_str(&body).expect("the list");
    let port = &listed[0]["Ports"][0];
    assert_eq!(port["PrivatePort"], 80, "{body}");
    assert_eq!(port["PublicPort"], 8080, "{body}");
    assert_eq!(port["Type"], "tcp", "{body}");

    // `docker inspect` reports what the container declares and where it is published.
    let (status, body) = request(&harness.socket, "GET", &format!("/containers/{id}/json"), None, &[]).await;
    assert_eq!(status, 200);
    let inspected: serde_json::Value = serde_json::from_str(&body).expect("the inspect");
    assert_eq!(inspected["Config"]["ExposedPorts"]["80/tcp"], serde_json::json!({}), "{body}");
    assert_eq!(inspected["NetworkSettings"]["Ports"]["80/tcp"][0]["HostPort"], "8080", "{body}");

    // One port number per workspace: a second container asking for 8080 is refused, naming the holder.
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=api", Some(&publishing), &[]).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("already published in this workspace"), "{body}");
    assert!(body.contains("'ctr-web'"), "the refusal names the container that holds it: {body}");

    // Stopping the holder gives the number back, so the same create then works.
    let (status, _) = request(&harness.socket, "POST", &format!("/containers/{id}/stop"), None, &[]).await;
    assert_eq!(status, 204);
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=api", Some(&publishing), &[]).await;
    assert_eq!(status, 201, "the number is free once the holder stops: {body}");

    // `--expose` alone declares and publishes nothing; `-P` publishes the declared port at its own number.
    let exposing = serde_json::json!({ "Image": "alpine:3.20", "ExposedPorts": { "9090/tcp": {} } }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=declared", Some(&exposing), &[]).await;
    assert_eq!(status, 201, "{body}");
    let declared_id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let (status, body) = request(&harness.socket, "GET", &format!("/containers/{declared_id}/port"), None, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&body).expect("the ports"), serde_json::json!({}), "a declaration publishes nothing");

    let publishing_all = serde_json::json!({
        "Image": "alpine:3.20",
        "ExposedPorts": { "9090/tcp": {} },
        "HostConfig": { "PublishAllPorts": true },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=all", Some(&publishing_all), &[]).await;
    assert_eq!(status, 201, "{body}");
    let all_id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let (status, body) = request(&harness.socket, "GET", &format!("/containers/{all_id}/port"), None, &[]).await;
    assert_eq!(status, 200);
    let ports: serde_json::Value = serde_json::from_str(&body).expect("the ports");
    assert_eq!(ports["9090/tcp"][0]["HostPort"], "9090", "-P publishes at the container's own number: {body}");

    // What is **not** served is refused by name rather than dropped: a host IP (the port is the gateway's,
    // not the host's) and UDP (a fragment carries no port to translate).
    let host_ip = serde_json::json!({
        "Image": "alpine:3.20",
        "HostConfig": { "PortBindings": { "80/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "8080" }] } },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=host-ip", Some(&host_ip), &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("host IP"), "{body}");
    assert!(body.contains("workspace's gateway"), "and it says where the port lives: {body}");

    let udp = serde_json::json!({
        "Image": "alpine:3.20",
        "HostConfig": { "PortBindings": { "53/udp": [{ "HostIp": "", "HostPort": "5353" }] } },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=udp", Some(&udp), &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("udp") && body.contains("fragment"), "{body}");
}

#[tokio::test]
async fn the_prune_doors_delete_what_nothing_needs_and_keep_what_a_workspace_was_promised() {
    let harness = a_server_with("prune", true, true).await;
    let store = ImageStore::new(harness._root.join("container-images"));
    // An image nothing references and no allow list names — the only thing `-a` may take.
    let extra = an_unallowed_image(&store);

    // A container from the allowed image, so that image is **referenced** as well as promised.
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sh"] }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");

    // The **default** prune is `dangling=true`: only images with no tag at all. The fixture's extra image
    // carries a tag, so nothing goes and the client is told exactly that.
    let (status, body) = request(&harness.socket, "POST", "/images/prune", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the prune answer");
    assert_eq!(answer["ImagesDeleted"].as_array().expect("a list").len(), 0, "{body}");
    assert!(store.get_image(&extra.id).is_ok(), "a tagged image is not dangling");

    // A filter this build does not honour is refused by name: a prune that ignored `until` would delete
    // what the operator meant to keep.
    let (status, body) = request(
        &harness.socket,
        "POST",
        "/images/prune?filters=%7B%22until%22%3A%7B%2224h%22%3Atrue%7D%7D",
        None,
        &[],
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("until"), "{body}");

    // `-a` (`dangling=false`): the unreferenced, unpromised image goes with its blobs; the workspace's own
    // image stays — it is both referenced by a container and named by its allow list.
    let (status, body) = request(
        &harness.socket,
        "POST",
        "/images/prune?filters=%7B%22dangling%22%3A%7B%22false%22%3Atrue%7D%7D",
        None,
        &[],
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the prune answer");
    let deleted = answer["ImagesDeleted"].as_array().expect("a list");
    assert!(
        deleted.iter().any(|entry| entry["Deleted"] == extra.id.to_string()),
        "the unreferenced image is gone: {body}"
    );
    assert!(
        deleted
            .iter()
            .any(|entry| entry["Untagged"].as_str().unwrap_or_default().ends_with("ubuntu:24.04")),
        "and its tag is reported as untagged (the store writes the full reference): {body}"
    );
    assert!(answer["SpaceReclaimed"].as_u64().expect("bytes") > 0, "{body}");
    assert!(store.get_image(&extra.id).is_err(), "and it is out of the catalogue");
    assert!(store.get_image(&harness.image.id).is_ok(), "while the workspace's own image stays");
    assert!(
        !store.blob_path(&extra.layers[0].digest).exists(),
        "and the layer only it named is collected"
    );

    // A workspace that is not an image administrator cannot prune the shared store.
    let ordinary = a_server("prune-ordinary", true).await;
    let (status, body) = request(&ordinary.socket, "POST", "/images/prune", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("image administrator"), "{body}");

    // `docker container prune`: the workspace's **stopped** containers go, a running one stays.
    let (status, _) = request(&harness.socket, "POST", &format!("/containers/{}/start", "web"), None, &[]).await;
    assert_eq!(status, 204);
    let (status, body) = request(&harness.socket, "POST", "/containers/prune", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the prune answer");
    assert_eq!(answer["ContainersDeleted"].as_array().expect("a list").len(), 0, "a running one is untouched");
    let (status, body) = request(&harness.socket, "GET", "/containers/json", None, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&body).expect("the list").as_array().expect("a list").len(), 1);

    // `docker volume prune`: a volume no container mounts goes.
    let volume = serde_json::json!({ "Name": "scratch" }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/volumes/create", Some(&volume), &[]).await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = request(&harness.socket, "POST", "/volumes/prune", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the prune answer");
    assert_eq!(answer["VolumesDeleted"][0], "scratch", "{body}");

    // The two doors a `docker system prune` also asks delete nothing, and say so in the client's own shape
    // rather than answering 501 (every build is fresh; the networks are the deployment's own).
    let (status, body) = request(&harness.socket, "POST", "/build/prune", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&body).expect("json")["SpaceReclaimed"], 0);
    let (status, body) = request(&harness.socket, "POST", "/networks/prune", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&body).expect("json")["NetworksDeleted"].as_array().expect("a list").len(), 0);
}

#[tokio::test]
async fn build_prune_answers_the_cache_shape_the_client_reads() {
    // `docker build prune` had nothing to say while there was no build cache; now it reports what it
    // dropped, in Docker's own shape (`CachesDeleted` and `SpaceReclaimed`), even when that is nothing.
    let harness = a_server("build-prune", true).await;
    let (status, body) = request(&harness.socket, "POST", "/build/prune", Some(""), &[]).await;
    assert_eq!(status, 200, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("the answer");
    assert!(answer["CachesDeleted"].is_array(), "{body}");
    assert!(answer["SpaceReclaimed"].is_number(), "{body}");
}

#[tokio::test]
async fn a_healthcheck_the_client_asks_for_shows_in_ps_and_inspect() {
    let harness = a_server("health", true).await;
    // The client's own body: `--health-cmd`, a fast interval and one retry (`docker run --health-cmd …`).
    // The fixture's `exec` always answers exit 3, so the container goes **unhealthy** on its own.
    let create = serde_json::json!({
        "Image": "alpine:3.20",
        "Cmd": ["sh"],
        "Healthcheck": { "Test": ["CMD-SHELL", "exit 3"], "Interval": 20_000_000u64, "Timeout": 1_000_000_000u64, "Retries": 1 },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=checked", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let (status, _) = request(&harness.socket, "POST", &format!("/containers/{id}/start"), Some(""), &[]).await;
    assert_eq!(status, 204);

    // The runner is a thread of the manager's: give it a moment to record the first failures.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (_, body) = request(&harness.socket, "GET", &format!("/containers/{id}/json"), None, &[]).await;
        let json: serde_json::Value = serde_json::from_str(&body).expect("the inspect");
        if json["State"]["Health"]["Status"] == "unhealthy" {
            // What the Docker client reads: the status word, the streak, and the log of what the check
            // said (the fixture's `exec` answers exit 3).
            assert!(json["State"]["Health"]["FailingStreak"].as_u64().unwrap_or(0) >= 1, "{body}");
            assert_eq!(json["State"]["Health"]["Log"][0]["ExitCode"], 3, "{body}");
            assert_eq!(json["Config"]["Healthcheck"]["Test"][0], "CMD-SHELL", "{body}");
            assert_eq!(json["Config"]["Healthcheck"]["Retries"], 1, "{body}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the check never failed: {body}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // `docker ps` says it in its STATUS column, which is where a person reads it.
    let (_, body) = request(&harness.socket, "GET", "/containers/json?all=1", None, &[]).await;
    let listed: serde_json::Value = serde_json::from_str(&body).expect("the listing");
    let status = listed[0]["Status"].as_str().unwrap_or_default().to_string();
    assert!(status.ends_with("(unhealthy)"), "the ps status carries it: {status}");

    // `--no-healthcheck` from a client **disables** the check: the container has none, and no runner.
    let create = serde_json::json!({
        "Image": "alpine:3.20",
        "Cmd": ["sh"],
        "Healthcheck": { "Test": ["NONE"] },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=none", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let (status, _) = request(&harness.socket, "POST", &format!("/containers/{id}/start"), Some(""), &[]).await;
    assert_eq!(status, 204);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_, body) = request(&harness.socket, "GET", &format!("/containers/{id}/json"), None, &[]).await;
    let json: serde_json::Value = serde_json::from_str(&body).expect("the inspect");
    assert_eq!(json["State"]["Health"], serde_json::Value::Null, "no check, no health: {body}");
    let (_, body) = request(&harness.socket, "GET", "/containers/json?all=1", None, &[]).await;
    let listed: serde_json::Value = serde_json::from_str(&body).expect("the listing");
    let none = listed.as_array().expect("a list").iter().find(|row| row["Names"][0] == "/none").cloned().expect("the container");
    assert!(!none["Status"].as_str().unwrap_or_default().contains("healthy"), "{none}");
}

#[tokio::test]
async fn the_container_archive_head_get_and_put_work_over_the_workspace_socket() {
    let harness = a_server("cp-archive", true).await;
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sh"] }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("the create")["Id"]
        .as_str().expect("an id").to_string();
    let bundle = harness._root
        .join("runtime/containers")
        .join(harness_docker_containers::workspace_key("ws-1"))
        .join(&id);
    // The API fixture has no mount namespace, so give its fake runtime the merged-root files to archive.
    std::fs::create_dir_all(bundle.join("rootfs/etc")).expect("the rootfs");
    std::fs::write(bundle.join("rootfs/etc/motd"), b"from the container\n").expect("the file");

    // `HEAD`: Docker's stat is base64 JSON in this exact header.
    let (status, head, _) = request_headers(
        &harness.socket,
        "HEAD",
        &format!("/containers/{id}/archive?path=/etc/motd"),
        None,
        &[],
    ).await;
    assert_eq!(status, 200, "{head}");
    let encoded = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("x-docker-container-path-stat").then(|| value.trim())
    }).expect("the path stat header");
    let stat: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD.decode(encoded).expect("base64")
    ).expect("the stat JSON");
    assert_eq!(stat["name"], "motd");
    assert_eq!(stat["size"], 19);

    // `GET`: a tar the Docker client can unpack, with the named file at the top level.
    let (status, _head, archive) = request_bytes(
        &harness.socket,
        "GET",
        &format!("/containers/{id}/archive?path=/etc/motd"),
        &[],
        &[],
    ).await;
    assert_eq!(status, 200);
    let mut reader = tar::Archive::new(std::io::Cursor::new(archive));
    let mut entries = reader.entries().expect("entries");
    let mut entry = entries.next().expect("the file").expect("a tar entry");
    assert_eq!(entry.path().expect("the name").to_string_lossy(), "motd");
    let mut contents = String::new();
    std::io::Read::read_to_string(&mut entry, &mut contents).expect("the bytes");
    assert_eq!(contents, "from the container\n");

    // `PUT`: the tar is unpacked into the container's root, not the host's.
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(10);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "from-host", &b"from host!"[..]).expect("the entry");
    let archive = builder.into_inner().expect("the tar");
    let (status, _head, _) = request_bytes(
        &harness.socket,
        "PUT",
        &format!("/containers/{id}/archive?path=/tmp"),
        &archive,
        &[("content-type", "application/x-tar")],
    ).await;
    assert_eq!(status, 200);
    assert_eq!(std::fs::read(bundle.join("rootfs/tmp/from-host")).expect("the copied file"), b"from host!");

    // A query path that would climb out of the container is refused, and never resolves against the host.
    let (status, body) = request(
        &harness.socket,
        "GET",
        &format!("/containers/{id}/archive?path=/../../etc/passwd"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert!(!body.contains("root:x:"), "the host's passwd did not leak");
}

#[tokio::test]
async fn a_field_that_escapes_the_workspace_is_refused_with_the_sentence_the_docker_client_prints() {
    let harness = a_server("refusals", true).await;

    // `--privileged`: the policy's refusal, in the shape the CLI prints verbatim.
    let privileged = serde_json::json!({
        "Image": "alpine:3.20",
        "HostConfig": { "Privileged": true },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=bad", Some(&privileged), &[]).await;
    assert_eq!(status, 403, "{body}");
    let message: serde_json::Value = serde_json::from_str(&body).expect("the refusal");
    let sentence = message["message"].as_str().expect("a message");
    assert!(sentence.contains("Privileged"), "{sentence}");
    assert!(sentence.contains("unprivileged"), "and it says what is true instead: {sentence}");

    // A path **outside the workspace**: a workspace may only see paths inside its own root
    // (`specs/feature-sandboxed-containers.md` §7.3). The operator's port is the one that may go
    // anywhere, and this is a workspace socket.
    let bound = serde_json::json!({
        "Image": "alpine:3.20",
        "HostConfig": { "Binds": ["/etc:/host-etc"] },
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=bad", Some(&bound), &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("is not inside this workspace"), "{body}");

    // A pull: an endpoint the harness **does** serve, refused here because this workspace is not an
    // image administrator — the sentence says who can do it instead.
    let (status, body) = request(&harness.socket, "POST", "/images/create?fromImage=ubuntu", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cannot pull"), "{body}");
    // And an endpoint that is neither served nor refused by a switch is named rather than silently
    // accepted.
    let (status, body) = request(&harness.socket, "POST", "/networks/create", None, &[]).await;
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("does not implement"), "{body}");

    // An image that is not on the allow list: refused by name, with the reason.
    let other = serde_json::json!({ "Image": "ubuntu:24.04" }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=other", Some(&other), &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("no image"), "it is not in the store at all: {body}");

    // A container that is not in this workspace is **not found**, never forbidden: the scope is the
    // workspace, so nothing outside it is even named (requirement 10).
    let (status, body) = request(&harness.socket, "GET", "/containers/somebody-elses/json", None, &[]).await;
    assert_eq!(status, 404, "{body}");
    assert!(body.contains("no container"), "{body}");
}

#[tokio::test]
async fn a_workspace_whose_switch_is_off_is_refused_everything_with_one_sentence() {
    let harness = a_server("off", false).await;
    for (method, target) in [("GET", "/_ping"), ("GET", "/containers/json"), ("GET", "/images/json")] {
        let (status, body) = request(&harness.socket, method, target, None, &[]).await;
        assert_eq!(status, 403, "{method} {target}: {body}");
        assert!(body.contains("not enabled for this workspace"), "{body}");
    }
}

#[tokio::test]
async fn a_client_cannot_name_another_workspace_through_the_socket() {
    let harness = a_server("scope", true).await;
    // The socket *is* a workspace: a header naming another one is ignored, so a container created here
    // belongs to the workspace whose socket it came through.
    let create = serde_json::json!({ "Image": "alpine:3.20" }).to_string();
    let (status, body) = request(
        &harness.socket,
        "POST",
        "/containers/create?name=sneaky",
        Some(&create),
        &[("x-harness-workspace", "ws-2")],
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).expect("the answer")["Id"].as_str().expect("an id").to_string();
    assert!(id.len() == 64);
    // The container is in the socket's workspace, which is what its own listing shows.
    let (_, body) = request(&harness.socket, "GET", "/containers/json", None, &[]).await;
    assert!(body.contains("/sneaky"), "{body}");
}

#[tokio::test]
async fn a_create_that_names_no_image_is_refused_and_one_that_names_a_bad_name_is_too() {
    let harness = a_server("bad-create", true).await;
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=empty", Some("{}"), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("needs an image"), "{body}");
    let create = serde_json::json!({ "Image": "alpine:3.20" }).to_string();
    // Percent-encoded, as a real client sends it: a raw space in the request target is malformed HTTP,
    // and the server is right to answer nothing at all to it.
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=Not%20A%20Name", Some(&create), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("not a valid container name"), "{body}");
}

#[tokio::test]
async fn only_an_image_administrator_may_reach_the_store() {
    // The operator's second switch: running an allowed image is one power, changing what every
    // workspace can run is another. This is the socket's view of it, which is the same policy the
    // agent's tools and the admin port go through.
    let ordinary = a_server("images-ordinary", true).await;
    let (status, body) = request(&ordinary.socket, "POST", "/images/create?fromImage=alpine&tag=3.20", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cannot pull"), "{body}");
    assert!(body.contains("ask the operator"), "and it says who can: {body}");
    let (status, body) = request(&ordinary.socket, "DELETE", &format!("/images/{}", ordinary.image.id), None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cannot remove images"), "{body}");
    let (status, body) = request(&ordinary.socket, "POST", "/build", None, &[]).await;
    assert_eq!(status, 403, "{body}");

    let administrator = a_server_with("images-admin", true, true).await;
    // Allowed by the policy now — and the pull itself fails offline, which is the **proof** it was
    // attempted rather than refused: a registry that is not listening answers, and the sentence says so.
    let (status, body) = request(
        &administrator.socket,
        "POST",
        "/images/create?fromImage=127.0.0.1:9/nothing&tag=latest",
        None,
        &[],
    )
    .await;
    assert_ne!(status, 403, "an image administrator is not refused by the policy: {body}");
    assert!(body.contains("cannot reach") || body.contains("not in the registry"), "{body}");

    // Removing an image really removes it, and reclaims the layers no other image names.
    let (status, body) =
        request(&administrator.socket, "DELETE", &format!("/images/{}", administrator.image.id), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Deleted"), "{body}");
    let (status, body) = request(&administrator.socket, "GET", "/images/json", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "[]", "the image is gone: {body}");

    // `docker push` is **implemented** now: a tag that names a registry which is not listening fails with
    // the connection in the sentence — which is the proof the policy let it through rather than refusing
    // it (the registry client itself is tested against a scripted registry in `harness-docker-images`).
    let store = ImageStore::new(administrator._root.join("container-images"));
    // The image this test removed above is put back (with a tag that names a registry which is not
    // listening): the push has to *reach* the connection to prove the policy let it through.
    let pushed_image = an_image(&store);
    let remote = harness_docker_images::ImageRef::parse("127.0.0.1:9/library/app:1").expect("a tag");
    store.add_ref(&pushed_image.id, remote).expect("the tag");
    let (status, body) =
        request(&administrator.socket, "POST", "/images/127.0.0.1:9/library/app/push?tag=1", None, &[]).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("127.0.0.1:9") || body.contains("cannot reach"), "{body}");

    // An ordinary workspace is refused the door itself, before any connection is attempted.
    let ordinary_for_push = a_server("push-ordinary", true).await;
    let (status, body) =
        request(&ordinary_for_push.socket, "POST", "/images/127.0.0.1:9/library/app/push?tag=1", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cannot push"), "{body}");

    // **The doors the fallback used to answer with a bare `405`.** `load`, `search` and `prune` are
    // single-segment `/images/…` paths, which the `/images/{name}` **removal** route shadows: axum
    // answered "method not allowed" with an empty body, so the `docker` CLI printed its own *"request
    // returned 405 Method Not Allowed … check if the server supports the requested API version"*
    // instead of our sentence (measured with the real client, and with `curl` — 405, no body). They are
    // named routes now, judged by the same switch as every other store verb. `load` **and** `prune` are
    // implemented (`an_image_archive_is_loaded_through_the_socket_and_exported_again`, and
    // `the_prune_doors_delete_what_nothing_needs_and_keep_what_a_workspace_was_promised`); `search` is a
    // registry catalogue browse this build does not do, and says so.
    let (status, body) = request(&ordinary.socket, "POST", "/images/prune?filters=%7B%7D", None, &[]).await;
    assert_eq!(status, 403, "the store's switch decides a prune too: {body}");
    assert!(body.contains("image administrator"), "the switch's sentence: {body}");
    let (status, body) = request(&administrator.socket, "POST", "/images/prune?filters=%7B%7D", None, &[]).await;
    assert_eq!(status, 200, "an administrator may prune: {body}");
    assert!(
        serde_json::from_str::<serde_json::Value>(&body).expect("json")["ImagesDeleted"].is_array(),
        "in the shape the client reads: {body}"
    );

    let (status, body) = request(&ordinary.socket, "GET", "/images/search?term=alpine", None, &[]).await;
    assert_eq!(status, 403, "search is the store's: {body}");
    assert!(body.contains("image administrator"), "the switch's sentence: {body}");
    let (status, body) = request(&administrator.socket, "GET", "/images/search?term=alpine", None, &[]).await;
    assert_eq!(status, 501, "search remains a capability this build lacks: {body}");
    assert!(body.contains("not implemented yet"), "{body}");
}

#[tokio::test]
async fn an_image_archive_is_loaded_through_the_socket_and_exported_again() {
    // `docker load` and `docker save` (§6.6, P5): the archive is the interface between this store and
    // every other machine's daemon. The **policy** is the store's switch for the import, and the allow
    // list for the export — a workspace may export an image it is allowed to *run*, because it can read
    // that rootfs from inside a container of it anyway.
    let administrator = a_server_with("archive-admin", true, true).await;
    let (archive, layer) = an_archive("probe:archived");
    let (status, _, body) = request_bytes(
        &administrator.socket,
        "POST",
        "/images/load",
        &archive,
        &[("content-type", "application/x-tar")],
    )
    .await;
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("Loaded image: docker.io/library/probe:archived"), "{text}");
    assert!(text.contains("\"status\":\"ok\""), "and the last line says what happened: {text}");

    // The image is in the catalogue under the tag the archive named, with the layer it carried.
    let (status, listed) = request(&administrator.socket, "GET", "/images/json", None, &[]).await;
    assert_eq!(status, 200);
    assert!(listed.contains("probe:archived"), "{listed}");

    // …and it comes back out as an archive `docker load` reads: the same layer bytes and the same tag.
    let (status, head, exported) =
        request_bytes(&administrator.socket, "GET", "/images/probe:archived/get", &[], &[]).await;
    assert_eq!(status, 200, "{head}");
    assert!(head.contains("application/x-tar"), "{head}");
    let mut found = BTreeMap::new();
    let mut reader = tar::Archive::new(std::io::Cursor::new(exported));
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        let name = entry.path().expect("a name").to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes).expect("the bytes");
        found.insert(name, bytes);
    }
    let layer_name = format!("{}/layer.tar", Digest::of_bytes(&layer).hex());
    assert_eq!(found.get(&layer_name).map(Vec::as_slice), Some(layer.as_slice()), "the layer, byte for byte");
    let manifest: serde_json::Value =
        serde_json::from_slice(&found["manifest.json"]).expect("manifest.json is JSON");
    assert_eq!(manifest[0]["RepoTags"][0], "docker.io/library/probe:archived");

    // The route the real client uses is `GET /images/get?names=…`, and it is the one that can carry
    // **several** images in one archive: each gets its own `manifest.json` entry naming its layers.
    let (status, head, both) = request_bytes(
        &administrator.socket,
        "GET",
        "/images/get?names=alpine:3.20,probe:archived",
        &[],
        &[],
    )
    .await;
    assert_eq!(status, 200, "{head}");
    let mut found = BTreeMap::new();
    let mut reader = tar::Archive::new(std::io::Cursor::new(both));
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        let name = entry.path().expect("a name").to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes).expect("the bytes");
        found.insert(name, bytes);
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&found["manifest.json"]).expect("manifest.json is JSON");
    let entries = manifest.as_array().expect("an array of images");
    assert_eq!(entries.len(), 2, "one entry per image: {manifest}");
    let tags: Vec<&str> = entries.iter().filter_map(|entry| entry["RepoTags"][0].as_str()).collect();
    assert!(tags.contains(&"docker.io/library/alpine:3.20"), "{tags:?}");
    assert!(tags.contains(&"docker.io/library/probe:archived"), "{tags:?}");

    // An **ordinary** workspace may not load (the store's switch) …
    let ordinary = a_server("archive-ordinary", true).await;
    let (status, _, body) = request_bytes(&ordinary.socket, "POST", "/images/load", &archive, &[]).await;
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 403, "{text}");
    assert!(text.contains("image administrator"), "{text}");
    // … but it may export the image it is allowed to run (the allow list, not the switch) …
    let (status, head, _) = request_bytes(&ordinary.socket, "GET", "/images/alpine:3.20/get", &[], &[]).await;
    assert_eq!(status, 200, "the fixture's image is on its allow list: {head}");
    // … and not one it is not allowed to run, which is refused with the allow list's sentence.
    let store = ImageStore::new(ordinary._root.join("container-images"));
    an_unallowed_image(&store);
    let (status, body) = request(&ordinary.socket, "GET", "/images/ubuntu:24.04/get", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("not allowed in this workspace"), "{body}");
}

#[tokio::test]
async fn the_build_door_reads_the_legacy_client_s_query_and_refuses_what_this_engine_cannot_do() {
    // `POST /build` (§6.6): the context is the body, and the query carries the Dockerfile's name, the
    // tags and the flags. What the engine cannot honour is refused **by name** here, before the builder
    // runs — a build that quietly ignored `--pull` or a `--target` would produce an image nobody asked
    // for. (The engine itself is tested live in `harness-docker-build`, which has a real runtime.)
    let administrator = a_server_with("build-admin", true, true).await;
    let context = a_tar(&[("notes.txt", b"no Dockerfile here")]);
    let (status, _, body) = request_bytes(
        &administrator.socket,
        "POST",
        "/build",
        &context,
        &[("content-type", "application/x-tar")],
    )
    .await;
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("Dockerfile"), "the sentence names the file it looked for: {text}");

    // `--cache-from` is **served** now (§11.1) and `--no-cache` is honoured: both reach the engine, so
    // what they answer here is the engine's own sentence about the missing Dockerfile — not a refusal.
    for (query, needle) in [
        ("target=builder", "every stage"),
        ("pull=1", "never pulls"),
        ("cachefrom=other:1", "Dockerfile"),
        ("nocache=1", "Dockerfile"),
        ("platform=linux/arm64", "host it runs on"),
    ] {
        let (status, _, body) =
            request_bytes(&administrator.socket, "POST", &format!("/build?{query}"), &context, &[]).await;
        let text = String::from_utf8_lossy(&body).into_owned();
        assert_eq!(status, 400, "{query}: {text}");
        assert!(text.contains(needle), "{query}: {text}");
    }
    let (status, _, body) =
        request_bytes(&administrator.socket, "POST", "/build?dockerfile=../Dockerfile", &context, &[]).await;
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("inside the build context"), "{text}");

    // The door is the store's switch: an ordinary workspace may not build, and the sentence says why.
    let ordinary = a_server("build-ordinary", true).await;
    let (status, body) = request(&ordinary.socket, "POST", "/build", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cannot build images"), "{body}");
}

/// A tar of the given files, which is what a build request's body is.
fn a_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, *bytes).expect("a tar entry");
    }
    builder.into_inner().expect("the tar")
}

#[tokio::test]
async fn an_image_can_be_tagged_and_a_container_committed_through_the_socket() {
    // `docker tag` and `docker commit` (§6.6's store verbs): a tag is the store's own `add_ref` — the call
    // a pull and a build already use — and a commit is the same seam a build commits on, the container's
    // overlay upper as one layer over the image it was created from.
    let administrator = a_server_with("tag-commit", true, true).await;
    let (status, _, body) =
        request_bytes(&administrator.socket, "POST", "/images/alpine:3.20/tag?repo=mine&tag=1", &[], &[]).await;
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    let (status, listed) = request(&administrator.socket, "GET", "/images/json", None, &[]).await;
    assert_eq!(status, 200);
    assert!(listed.contains("docker.io/library/mine:1"), "the second name is in the listing: {listed}");
    // Tagging again (the same name, or one that moves) is not an error: a tag is a name, and a name moves.
    let (status, _, _) =
        request_bytes(&administrator.socket, "POST", "/images/alpine:3.20/tag?repo=mine&tag=1", &[], &[]).await;
    assert_eq!(status, 201);
    let (status, _, body) = request_bytes(&administrator.socket, "POST", "/images/alpine:3.20/tag?repo=mine", &[], &[]).await;
    assert_eq!(status, 400, "{}", String::from_utf8_lossy(&body));

    let (status, body) = request(
        &administrator.socket,
        "POST",
        "/containers/create",
        Some(r#"{"Image":"alpine:3.20","Cmd":["/bin/sh"]}"#),
        &[],
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let created: serde_json::Value = serde_json::from_str(&body).expect("json");
    let id = created["Id"].as_str().expect("an id").to_string();
    let (status, _, body) = request_bytes(
        &administrator.socket,
        "POST",
        &format!("/commit?container={id}&repo=committed&tag=1&comment=from+a+test"),
        &[],
        &[],
    )
    .await;
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 201, "{text}");
    assert!(text.contains("\"Id\":\"sha256:"), "the answer names the image: {text}");
    let (status, listed) = request(&administrator.socket, "GET", "/images/json", None, &[]).await;
    assert_eq!(status, 200);
    assert!(listed.contains("docker.io/library/committed:1"), "{listed}");

    // `docker diff` and `docker port` on the same container. The **path** is the point of the first one:
    // Docker's Engine API spells it `/containers/{id}/changes`, and the CLI asks for exactly that, so a
    // handler routed at `/diff` was unreachable from the real client (measured: `docker diff` answered
    // *"the harness does not implement GET /containers/<id>/changes"*). Nothing here changed anything — a
    // created container has an empty upper — so the answer is the empty array. The port answer is empty
    // because this container published nothing (§13.8).
    let (status, listed) = request(&administrator.socket, "GET", &format!("/containers/{id}/changes"), None, &[]).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed.trim(), "[]", "a fresh container changed nothing: {listed}");
    let (status, published) = request(&administrator.socket, "GET", &format!("/containers/{id}/port"), None, &[]).await;
    assert_eq!(status, 200, "{published}");
    assert_eq!(published.trim(), "{}", "{published}");
    let (status, missing) = request(&administrator.socket, "GET", "/containers/nope/changes", None, &[]).await;
    assert_eq!(status, 404, "{missing}");

    // Both are the store's switch: an ordinary workspace may do neither.
    let ordinary = a_server("tag-ordinary", true).await;
    let (status, body) = request(&ordinary.socket, "POST", "/images/alpine:3.20/tag?repo=mine&tag=2", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cannot tag"), "{body}");
    let (status, body) = request(&ordinary.socket, "POST", &format!("/commit?container={id}"), None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cannot commit"), "{body}");
}

#[tokio::test]
async fn the_metadata_verbs_answer_from_the_store_and_from_the_process_table() {
    let administrator = a_server_with("metadata", true, true).await;

    // `docker history`: the fixture's configuration records none, so the answer is one entry per layer
    // saying exactly that — with the layer's own digest and size, not a row of zeroes.
    let (status, body) = request(&administrator.socket, "GET", "/images/alpine:3.20/history", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let rows: serde_json::Value = serde_json::from_str(&body).expect("json");
    let rows = rows.as_array().expect("an array of entries");
    assert_eq!(rows.len(), 1, "{body}");
    assert!(
        rows[0]["CreatedBy"].as_str().unwrap_or_default().contains("no history"),
        "an image that recorded none says so: {body}"
    );
    assert!(rows[0]["Size"].as_u64().unwrap_or(0) > 0, "the layer's real size: {body}");
    assert!(rows[0]["Id"].as_str().unwrap_or_default().starts_with("sha256:"), "{body}");
    assert!(
        rows[0]["Tags"].as_array().map(|tags| tags.iter().any(|tag| tag == "docker.io/library/alpine:3.20")).unwrap_or(false),
        "the newest entry carries the tags: {body}"
    );

    // `docker info`: the deployment's own numbers.
    let (status, body) = request(&administrator.socket, "GET", "/info", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let info: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(info["Driver"], "harness", "there is no Docker daemon behind it: {body}");
    assert_eq!(info["Images"], 1, "{body}");
    assert!(info["NCPU"].as_u64().unwrap_or(0) >= 1, "{body}");
    assert!(info["MemTotal"].as_u64().unwrap_or(0) > 0, "{body}");
    assert_eq!(info["Containers"], 0, "nothing has been created on this socket yet: {body}");

    // `docker top`: the process table. The test's runtime double makes the container *this* process, which
    // is what makes the row assertable — the pid inside its namespace is its own.
    let (status, body) = request(
        &administrator.socket,
        "POST",
        "/containers/create",
        Some(r#"{"Image":"alpine:3.20","Cmd":["/bin/sh"]}"#),
        &[],
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let created: serde_json::Value = serde_json::from_str(&body).expect("json");
    let id = created["Id"].as_str().expect("an id").to_string();
    // A process table needs a **running** container: a created one has no processes, and says so.
    let (status, body) = request(&administrator.socket, "GET", &format!("/containers/{id}/top"), None, &[]).await;
    assert_eq!(status, 404, "a container that is not running has no process table: {body}");
    let (status, body) = request(&administrator.socket, "POST", &format!("/containers/{id}/start"), None, &[]).await;
    assert_eq!(status, 204, "{body}");
    let (status, body) = request(&administrator.socket, "GET", &format!("/containers/{id}/top"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let table: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(table["Titles"].as_array().map(Vec::len), Some(8), "the columns `docker top` prints: {body}");
    let rows = table["Processes"].as_array().expect("rows");
    let mine = std::process::id().to_string();
    assert!(
        rows.iter().any(|row| row[1].as_str() == Some(mine.as_str())),
        "the container's own process is in the table, by its in-namespace pid: {body}"
    );
    // `docker stats`: one sample from the container's own cgroup — the double makes the container this
    // test process, whose cgroup is real, so the numbers are real — and a **streamed** answer refused with
    // the flag that asks for a single one.
    let (status, body) = request(&administrator.socket, "GET", &format!("/containers/{id}/stats"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let stats: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert!(stats["memory_stats"]["usage"].as_u64().unwrap_or(0) > 0, "{body}");
    assert!(stats["pids_stats"]["current"].as_u64().unwrap_or(0) >= 1, "{body}");
    assert!(stats["cpu_stats"]["online_cpus"].as_u64().unwrap_or(0) >= 1, "{body}");
    // `stream=true` is the CLI's own default, and it is a **stream**: the first sample arrives at once
    // and the next a second later, each carrying the sample before it (`precpu_stats`), which is what a
    // client divides to show a CPU rate.
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::UnixStream::connect(&administrator.socket).await.expect("the socket");
    stream
        .write_all(format!("GET /containers/{id}/stats?stream=true HTTP/1.1\r\nHost: harness\r\n\r\n").as_bytes())
        .await
        .expect("the request");
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while text.matches("\"read\":").count() < 2 && tokio::time::Instant::now() < deadline {
        let mut buffer = [0u8; 4096];
        match tokio::time::timeout(Duration::from_millis(700), stream.read(&mut buffer)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(read)) => text.push_str(&String::from_utf8_lossy(&buffer[..read])),
            Ok(Err(err)) => panic!("the stream failed: {err}"),
            Err(_) => {}
        }
    }
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.matches("\"read\":").count() >= 2, "two samples, a second apart: {text}");
    assert!(text.contains("\"precpu_stats\""), "each sample carries the one before it: {text}");
    // `one-shot=true` (which `--no-stream` sets) is one sample and then the answer ends.
    let (status, body) = request(&administrator.socket, "GET", &format!("/containers/{id}/stats?one-shot=true"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body.matches("\"read\":").count(), 1, "exactly one sample: {body}");

    // A custom `ps` argument set is refused rather than ignored, and an unknown container is a 404.
    let (status, body) = request(&administrator.socket, "GET", &format!("/containers/{id}/top?ps_args=aux"), None, &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("ps"), "{body}");
    let (status, _) = request(&administrator.socket, "GET", "/containers/nope/top", None, &[]).await;
    assert_eq!(status, 404);

    // An ordinary workspace may read the history of an image it may run, and not of one it may not.
    let ordinary = a_server("metadata-ordinary", true).await;
    let (status, _) = request(&ordinary.socket, "GET", "/images/alpine:3.20/history", None, &[]).await;
    assert_eq!(status, 200, "the fixture's image is on its allow list");
    let store = ImageStore::new(ordinary._root.join("container-images"));
    an_unallowed_image(&store);
    let (status, body) = request(&ordinary.socket, "GET", "/images/ubuntu:24.04/history", None, &[]).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("not allowed in this workspace"), "{body}");
}

#[tokio::test]
async fn the_volume_verbs_are_the_workspaces_own_storage() {
    // `docker volume create/ls/inspect/rm` (§7.5): a volume is a **directory of the workspace**, so every
    // verb is the workspace's own business — and what the harness cannot honour (another driver, labels,
    // filters) is refused by name rather than answered as if it had been applied.
    let workspace = a_server("volumes", true).await;
    let (status, body) = request(&workspace.socket, "POST", "/volumes/create", Some(r#"{"Name":"data"}"#), &[]).await;
    assert_eq!(status, 201, "{body}");
    let volume: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(volume["Name"], "data");
    assert_eq!(volume["Driver"], "local");
    assert!(
        volume["Mountpoint"].as_str().unwrap_or_default().ends_with("volumes/data"),
        "the mountpoint is the workspace's own directory: {body}"
    );

    let (status, body) = request(&workspace.socket, "GET", "/volumes", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"Name\":\"data\""), "{body}");
    let (status, body) = request(&workspace.socket, "GET", "/volumes/data", None, &[]).await;
    assert_eq!(status, 200, "{body}");

    // What is not implemented is refused: another driver, labels, filters, and a name that would be a path.
    let (status, body) = request(&workspace.socket, "POST", "/volumes/create", Some(r#"{"Driver":"nfs"}"#), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("local"), "{body}");
    let (status, body) = request(&workspace.socket, "POST", "/volumes/create", Some(r#"{"Labels":{"a":"b"}}"#), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("labels"), "{body}");
    let (status, body) = request(&workspace.socket, "GET", "/volumes?filters=%7B%22dangling%22%3A%7B%22true%22%3Atrue%7D%7D", None, &[]).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = request(&workspace.socket, "POST", "/volumes/create", Some(r#"{"Name":"../escape"}"#), &[]).await;
    assert_eq!(status, 400, "{body}");

    // A create with no name generates one, like Docker.
    let (status, body) = request(&workspace.socket, "POST", "/volumes/create", Some("{}"), &[]).await;
    assert_eq!(status, 201, "{body}");
    let generated: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert!(!generated["Name"].as_str().unwrap_or_default().is_empty(), "{body}");

    let (status, _) = request(&workspace.socket, "DELETE", "/volumes/data", None, &[]).await;
    assert_eq!(status, 204);
    let (status, body) = request(&workspace.socket, "GET", "/volumes/data", None, &[]).await;
    assert_eq!(status, 404, "{body}");
}

#[tokio::test]
async fn the_event_stream_announces_what_happens_to_a_container() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let harness = a_server_with("events", true, true).await;

    // The stream is opened **first**: the bus is live, so an event before the subscription is not kept —
    // which is the honest shape, because a container does not survive the harness (requirement 4).
    let mut stream = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    stream
        .write_all(b"GET /events HTTP/1.1\r\nHost: harness\r\n\r\n")
        .await
        .expect("the request");
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (status, body) = request(
        &harness.socket,
        "POST",
        "/containers/create",
        Some(r#"{"Image":"alpine:3.20","Cmd":["/bin/sh"]}"#),
        &[],
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let created: serde_json::Value = serde_json::from_str(&body).expect("json");
    let id = created["Id"].as_str().expect("an id").to_string();
    let (status, body) = request(&harness.socket, "POST", &format!("/containers/{id}/start"), None, &[]).await;
    assert_ne!(status, 500, "{body}");

    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let mut buffer = [0u8; 4096];
        match tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buffer)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(read)) => seen.push_str(&String::from_utf8_lossy(&buffer[..read])),
            Ok(Err(err)) => panic!("the stream failed: {err}"),
            Err(_) => {}
        }
        if seen.contains("\"Action\":\"create\"") && seen.contains("\"Action\":\"start\"") {
            break;
        }
    }
    assert!(seen.contains("\"Type\":\"container\""), "the stream carries container events: {seen}");
    assert!(seen.contains("\"Action\":\"create\""), "{seen}");
    assert!(seen.contains("\"Action\":\"start\""), "{seen}");
    assert!(seen.contains("\"name\":"), "each event names the container: {seen}");

    // A **filter** is applied: a stream asked for `event=start` of the container named `web` carries the
    // starts of that container and nothing else.
    let mut filtered = tokio::net::UnixStream::connect(&harness.socket).await.expect("the socket");
    let filters = "%7B%22type%22%3A%5B%22container%22%5D%2C%22event%22%3A%5B%22start%22%5D%2C%22container%22%3A%5B%22web%22%5D%7D";
    filtered
        .write_all(format!("GET /events?filters={filters} HTTP/1.1\r\nHost: harness\r\n\r\n").as_bytes())
        .await
        .expect("the request");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(r#"{"Image":"alpine:3.20","Cmd":["/bin/sh"]}"#), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id: String = serde_json::from_str::<serde_json::Value>(&body).expect("json")["Id"].as_str().expect("an id").to_string();
    let (status, _) = request(&harness.socket, "POST", &format!("/containers/{id}/start"), None, &[]).await;
    assert_ne!(status, 500);
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let mut buffer = [0u8; 4096];
        match tokio::time::timeout(Duration::from_millis(300), filtered.read(&mut buffer)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(read)) => seen.push_str(&String::from_utf8_lossy(&buffer[..read])),
            Ok(Err(err)) => panic!("the stream failed: {err}"),
            Err(_) => {}
        }
        if seen.contains("\"Action\":\"start\"") {
            break;
        }
    }
    assert!(seen.contains("\"Action\":\"start\""), "the start passed the filter: {seen}");
    assert!(!seen.contains("\"Action\":\"create\""), "the create did not: {seen}");

    // `--since` in the past is a **sentence**: there is no history to replay, and an empty stream would
    // look like a quiet deployment. An unknown filter is refused by name, and `--until` in the past is a
    // stream that ends at once (which is what a finite answer to a live bus can be).
    let (status, body) = request(&harness.socket, "GET", "/events?since=2020-01-01T00:00:00Z", None, &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("no** event history") || body.contains("event history"), "{body}");
    let (status, body) = request(&harness.socket, "GET", "/events?filters=%7B%22label%22%3A%5B%22a%3Db%22%5D%7D", None, &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("label"), "{body}");
    let (status, body) = request(&harness.socket, "GET", "/events?until=2020-01-01T00:00:00Z", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    // The answer is a **stream**, so the wire form is chunked: a deadline that has passed ends it at once,
    // which the terminal `0` chunk (and no event) is what to look for.
    assert!(!body.contains("\"Action\""), "a deadline that has passed ends the stream at once: {body}");
    assert!(body.trim_start().starts_with('0'), "and the stream is closed: {body:?}");
}

#[tokio::test]
async fn a_workspace_socket_is_keyed_shortly_and_a_path_that_cannot_be_bound_says_so() {
    // Where the socket has to live is fixed by two things that fight each other: the runtime directory
    // follows the operator's database directory, and a unix socket path is capped at `SUN_LEN`
    // (`specs/feature-sandboxed-containers.md` §6.1). The directory is therefore keyed by a short digest
    // of the workspace id rather than by the id, and a deployment whose database directory is **still**
    // too deep gets our sentence instead of the kernel's.
    let root = scratch("socket-key");
    let workspace = "c92f2eae-582c-4b8f-96e8-62ad9650fedf";
    let socket = socket_path(&root.join("runtime/containers"), workspace);
    let key = harness_docker_containers::workspace_key(workspace);
    assert_eq!(key.len(), 12, "a short key: {key}");
    assert_eq!(socket, root.join("runtime/containers").join(&key).join("docker.sock"));
    assert!(!socket.to_string_lossy().contains(workspace), "the id is not the directory name: {}", socket.display());

    // Two workspaces do not share a socket, which is the whole point of the directory.
    let other = socket_path(&root.join("runtime/containers"), "another-workspace-id");
    assert_ne!(socket, other, "each workspace has its own socket");

    // The socket really binds at that keyed path, and the runtime directory is the only thing created.
    let served = socket.clone();
    let listener = tokio::spawn(async move {
        let router = axum::Router::new().route("/_ping", axum::routing::get(|| async { "OK" }));
        serve_workspace_socket(&served, router).await
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(socket.exists(), "the socket is bound at {}", socket.display());
    listener.abort();

    // A database directory deep enough to overflow `SUN_LEN` is refused with the number and the way out
    // — before anything is created, because no amount of retrying would help.
    let deep = std::path::Path::new("/tmp").join("d".repeat(140));
    let too_long = socket_path(&deep, workspace);
    let err = serve_workspace_socket(&too_long, axum::Router::new()).await.expect_err("cannot be bound");
    assert!(err.contains("may be at most 107"), "the refusal names the limit: {err}");
    assert!(err.contains("--database-dir"), "and what to do about it: {err}");
    assert!(!too_long.parent().expect("a parent").exists(), "nothing was created for it");
}

#[tokio::test]
async fn the_log_stream_is_framed_the_way_the_docker_client_reads_it() {
    // A `docker` client reads a `vnd.docker.raw-stream` as frames: the first byte is the stream number,
    // then three padding bytes and a big-endian length. A plain-text body is refused outright — real
    // output was *"unrecognized stream: 104"* (the `h` of the container's own log) until this framing
    // existed, so `docker logs` could not show anything at all.
    let harness = a_server("log-framing", true).await;
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sleep", "30"], "Tty": false }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).expect("the create answer")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    request(&harness.socket, "POST", &format!("/containers/{id}/start"), None, &[]).await;

    // The container's log file is what `docker logs` shows; write one the way the runtime would.
    let bundle = harness
        ._root
        .join("runtime/containers")
        .join(harness_docker_containers::workspace_key("ws-1"))
        .join(&id);
    std::fs::write(bundle.join("log"), "hello\n").expect("the container's log");

    let (status, _, body) =
        request_headers(&harness.socket, "GET", &format!("/containers/{id}/logs?stdout=1&stderr=1"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let bytes = body.as_bytes();
    assert_eq!(bytes[0], 1, "the stream number is stdout");
    assert_eq!(&bytes[1..4], &[0, 0, 0], "three padding bytes");
    assert_eq!(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]), 6, "the payload's length");
    assert_eq!(&body[8..], "hello\n", "and then the container's own bytes");

    // A **terminal** container is not framed: the daemon sends its bytes as they are, and `docker logs`
    // reads them that way for a container whose `Tty` is true.
    let tty = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sleep", "30"], "Tty": true }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=tty", Some(&tty), &[]).await;
    assert_eq!(status, 201, "{body}");
    let tty_id = serde_json::from_str::<serde_json::Value>(&body).expect("the create answer")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let bundle = harness
        ._root
        .join("runtime/containers")
        .join(harness_docker_containers::workspace_key("ws-1"))
        .join(&tty_id);
    std::fs::write(bundle.join("log"), "plain\n").expect("the container's log");
    let (status, body) =
        request(&harness.socket, "GET", &format!("/containers/{tty_id}/logs?stdout=1&stderr=1"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "plain\n", "a terminal container's log is unframed: {body:?}");
}

#[tokio::test]
async fn a_real_docker_client_s_versioned_requests_reach_the_same_verbs() {
    // A `docker` CLI does not call `/version`: it calls `/_ping`, reads `API-Version` **from the
    // response headers**, and then puts that version in every path. Both halves are what make a real
    // client work, and both were missing until one was pointed at this surface (`docker version` said
    // "the harness does not implement GET /v1.54/version").
    let harness = a_server("version-prefix", true).await;

    let (status, head, body) = request_headers(&harness.socket, "GET", "/_ping", None, &[]).await;
    assert_eq!((status, body.as_str()), (200, "OK"));
    assert!(head.to_lowercase().contains("api-version:"), "the client negotiates from this: {head}");
    assert!(head.contains(harness_docker_admin::api::API_VERSION), "and it is the version we serve: {head}");

    // The same verb, with and without the prefix, answers the same thing.
    let (plain_status, plain) = request(&harness.socket, "GET", "/images/json", None, &[]).await;
    let (versioned_status, versioned) =
        request(&harness.socket, "GET", "/v1.43/images/json", None, &[]).await;
    assert_eq!((plain_status, plain.as_str()), (versioned_status, versioned.as_str()), "the prefix changes nothing");
    assert_eq!(plain_status, 200, "{plain}");

    // A create/start through the versioned paths a real client uses, then a list that sees it.
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sleep", "30"], "Tty": false }).to_string();
    let (status, body) =
        request(&harness.socket, "POST", "/v1.43/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).expect("the create answer")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    let (status, body) = request(&harness.socket, "POST", &format!("/v1.43/containers/{id}/start"), None, &[]).await;
    assert_eq!(status, 204, "{body}");
    let (status, body) = request(&harness.socket, "GET", "/v1.43/containers/json", None, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("/web"), "{body}");

    // A version prefix on a route we do **not** serve is still refused by name — the prefix is dropped,
    // not blanket-accepted.
    let (status, body) = request(&harness.socket, "GET", "/v1.43/networks", None, &[]).await;
    assert_eq!(status, 501, "a route we do not serve is refused by name, not served: {body}");
    assert!(body.contains("does not implement"), "{body}");
}

#[tokio::test]
async fn the_docker_api_runs_exec_through_its_two_step_handshake() {
    // `docker exec` speaks this and nothing else: create an exec instance, then start it. What the client
    // reads is a **framed** stream (stdout is 1, stderr is 2) and, afterwards, the exit code from the
    // instance's own inspect — which is exactly the sequence here, over the real router.
    let harness = a_server("exec", true).await;
    let create = serde_json::json!({ "Image": "alpine:3.20", "Cmd": ["sleep", "30"], "Tty": false }).to_string();
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=web", Some(&create), &[]).await;
    assert_eq!(status, 201, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).expect("the create answer")["Id"]
        .as_str()
        .expect("an id")
        .to_string();
    request(&harness.socket, "POST", &format!("/containers/{id}/start"), None, &[]).await;

    // 1. The instance. A bad body and an empty command are refused with sentences.
    let (status, body) = request(&harness.socket, "POST", &format!("/containers/{id}/exec"), Some("{"), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("not valid JSON"), "{body}");
    let (status, body) = request(&harness.socket, "POST", &format!("/containers/{id}/exec"), Some("{}"), &[]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("needs a command"), "{body}");

    let exec_body = serde_json::json!({
        "AttachStdin": false, "AttachStdout": true, "AttachStderr": true, "Tty": false,
        "Cmd": ["echo", "hi"], "Env": ["GREETING=hi"]
    })
    .to_string();
    let (status, body) = request(&harness.socket, "POST", &format!("/containers/{id}/exec"), Some(&exec_body), &[]).await;
    assert_eq!(status, 201, "{body}");
    let exec_id = serde_json::from_str::<serde_json::Value>(&body).expect("the exec answer")["Id"]
        .as_str()
        .expect("an exec id")
        .to_string();

    // 2. Starting it: the answer is the multiplexed stream, and the environment reached the command.
    let (status, body) = request(
        &harness.socket,
        "POST",
        &format!("/exec/{exec_id}/start"),
        Some(serde_json::json!({ "Detach": false, "Tty": false }).to_string().as_str()),
        &[],
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let bytes = body.as_bytes();
    assert_eq!(bytes[0], 1, "stdout is stream 1");
    assert_eq!(&bytes[1..4], &[0, 0, 0], "three padding bytes");
    let length = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let stdout = String::from_utf8_lossy(&bytes[8..8 + length]).into_owned();
    assert_eq!(stdout, "ran: echo hi with [GREETING=hi]\n", "{body}");

    // 3. The instance's own inspect: the exit code a client reports.
    let (status, body) = request(&harness.socket, "GET", &format!("/exec/{exec_id}/json"), None, &[]).await;
    assert_eq!(status, 200, "{body}");
    let inspected: serde_json::Value = serde_json::from_str(&body).expect("the inspect");
    assert_eq!(inspected["Running"], false, "{body}");
    assert_eq!(inspected["ExitCode"], 3, "{body}");
    assert_eq!(inspected["ContainerID"], id, "{body}");

    // Restarting an instance the client already started is a conflict, not a second run.
    let (status, body) = request(&harness.socket, "POST", &format!("/exec/{exec_id}/start"), Some("{}"), &[]).await;
    assert_eq!(status, 409, "{body}");
    // …and an instance nobody created is not found.
    let (status, body) = request(&harness.socket, "GET", "/exec/nope/json", None, &[]).await;
    assert_eq!(status, 404, "{body}");
    assert!(body.contains("no exec 'nope'"), "{body}");

    // Both streams, when the command writes to both: stderr is stream 2.
    let exec_body = serde_json::json!({ "Cmd": ["sh", "-c", "complain"], "Tty": false }).to_string();
    let (_, body) = request(&harness.socket, "POST", &format!("/containers/{id}/exec"), Some(&exec_body), &[]).await;
    let second = serde_json::from_str::<serde_json::Value>(&body).expect("the exec answer")["Id"]
        .as_str()
        .expect("an exec id")
        .to_string();
    let (status, body) = request(&harness.socket, "POST", &format!("/exec/{second}/start"), Some("{}"), &[]).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("a complaint"), "the stderr frame is there: {body}");

    // A terminal without an upgrade is a sentence, not a hang: the fixture's runtime has no pty.
    let exec_body = serde_json::json!({ "Cmd": ["sh"], "Tty": true }).to_string();
    let (_, body) = request(&harness.socket, "POST", &format!("/containers/{id}/exec"), Some(&exec_body), &[]).await;
    let interactive = serde_json::from_str::<serde_json::Value>(&body).expect("the exec answer")["Id"]
        .as_str()
        .expect("an exec id")
        .to_string();
    let (status, body) = request(&harness.socket, "POST", &format!("/exec/{interactive}/start"), Some("{}"), &[]).await;
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("cannot give an exec a terminal"), "{body}");
    // A resize for an instance that never had a terminal is accepted and does nothing.
    let (status, _) = request(&harness.socket, "POST", &format!("/exec/{interactive}/resize?h=40&w=120"), Some(""), &[]).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn an_image_an_image_administrator_builds_runs_without_touching_the_settings() {
    // The whole point: a workspace that may administer images builds one and can **run it at once**,
    // because the same call that stored it allowed it for that workspace. The operator's dialog is
    // where the rule shows up, not a step anybody has to remember.
    let (harness, rules) = a_mutable_server("auto-allow-build", true, true).await;

    // A build context is a tar with a Dockerfile; `FROM scratch` needs no registry, so this runs offline.
    let mut builder = tar::Builder::new(Vec::new());
    let dockerfile = b"FROM scratch\nLABEL made=here\n";
    let mut header = tar::Header::new_gnu();
    header.set_size(dockerfile.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "Dockerfile", &dockerfile[..]).expect("the Dockerfile");
    let context = builder.into_inner().expect("the context");

    let (status, _head, body) = request_bytes(&harness.socket, "POST", "/build?t=mine:1&q=1", &context, &[]).await;
    let body = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("allowed for this workspace"), "the answer says it was allowed: {body}");
    assert_eq!(
        rules.lock().expect("the rules").as_slice(),
        &["docker.io/library/mine:1".to_string()],
        "the rule is the reference the build wrote, recorded once"
    );

    // …and the **next** request is judged with it: a container of that image is created, where before
    // this slice it would have been refused with the operator's sentence about the allow list.
    let (status, body) = request(&harness.socket, "POST", "/containers/create?name=made-here", Some(r#"{"Image":"mine:1"}"#), &[]).await;
    assert!(status == 201 || status == 200, "the image the workspace built is runnable at once: {body}");

    // A build that **fails** allows nothing: the rule list is exactly what the one successful build
    // wrote, so nothing was recorded for an image that was never stored.
    let mut builder = tar::Builder::new(Vec::new());
    let broken = b"FROM scratch\nFLY ME TO THE MOON\n";
    let mut header = tar::Header::new_gnu();
    header.set_size(broken.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "Dockerfile", &broken[..]).expect("the Dockerfile");
    let context = builder.into_inner().expect("the context");
    let (status, _head, body) = request_bytes(&harness.socket, "POST", "/build?t=never:1&q=1", &context, &[]).await;
    let body = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("FLY"), "{body}");
    assert_eq!(
        rules.lock().expect("the rules").as_slice(),
        &["docker.io/library/mine:1".to_string()],
        "a build that stored nothing allowed nothing"
    );
}
