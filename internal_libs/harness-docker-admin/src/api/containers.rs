//! Container verbs: create, inspect, start/stop/kill/restart/wait, remove, changes, attach, archive, ports, and the JSON shapes `docker ps`/`docker inspect` read.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

pub(crate) async fn containers(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::ListContainers) {
        return response;
    }
    // The **workspace is the scope**: this lists its containers and only its (requirement 10).
    match admin.manager.list(&workspace.reference) {
        Ok(records) => axum::Json(records.iter().map(container_json).collect::<Vec<_>>()).into_response(),
        Err(err) => internal(&err),
    }
}

/// `GET /containers/{id}/changes` — `docker diff`: what the container changed, against the image's tree.
///
/// The path is Docker's own (`/changes`), and so is the body: `Path` with `Kind` as the number the API
/// writes — **0** modified, **1** added, **2** deleted — which the client prints as `C`, `A` and `D`
/// beside each path. A read of a container of this workspace, like `inspect`.
pub(crate) async fn changes(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    // A read of a container of this workspace, like `inspect` and `logs`.
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    match admin.manager.changes(&workspace.reference, &id) {
        Ok(changes) => axum::Json(
            changes
                .iter()
                .map(|change| json!({ "Path": change.path, "Kind": change.kind.code() }))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(err) => not_found(&err),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ArchiveQuery {
    /// The path **inside** the container; Docker writes `/etc/motd`, not a host path.
    path: String,
}

/// `GET /containers/{id}/archive` — a tar of a container path, from its running root or a one-shot mount
/// of the stopped container's overlay (§6.2/P6).
pub(crate) async fn archive_get(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ArchiveQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    if let Err(err) = admin.manager.get(&workspace.reference, &id) {
        return not_found(&err);
    }
    let stat = match admin.manager.archive_stat(&workspace.reference, &id, &query.path) {
        Ok(stat) => stat,
        Err(err) => return not_found(&err),
    };
    let archive = match admin.manager.archive_out(&workspace.reference, &id, &query.path) {
        Ok(archive) => archive,
        Err(err) => return bad_request(&err),
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(
        serde_json::to_vec(&stat).expect("the container path stat is JSON"),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/x-tar")
        .header("x-docker-container-path-stat", encoded)
        .body(Body::from(archive))
        .unwrap_or_else(|err| internal(&format!("cannot answer the container archive: {err}")))
}

/// `HEAD /containers/{id}/archive` — the Docker stat, base64 JSON in the header it reads.
pub(crate) async fn archive_head(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ArchiveQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    if let Err(err) = admin.manager.get(&workspace.reference, &id) {
        return not_found(&err);
    }
    let stat = match admin.manager.archive_stat(&workspace.reference, &id, &query.path) {
        Ok(stat) => stat,
        Err(err) => return not_found(&err),
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(
        serde_json::to_vec(&stat).expect("the container path stat is JSON"),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("x-docker-container-path-stat", encoded)
        .body(Body::empty())
        .unwrap_or_else(|err| internal(&format!("cannot answer the container stat: {err}")))
}

/// `PUT /containers/{id}/archive` — unpack the request tar **inside** the container (running or stopped).
pub(crate) async fn archive_put(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<String>,
    Query(query): Query<ArchiveQuery>,
    request: axum::extract::Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let workspace = match admin.workspace_for(&parts.headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    // Writing inside a container grants no more authority than `exec` already does: the workspace could
    // start the same image and write the same file there, and both paths are confined to its own container.
    if let Err(response) = admin.judge(&workspace, &Action::Exec { id: id.clone() }) {
        return response;
    }
    if let Err(err) = admin.manager.get(&workspace.reference, &id) {
        return not_found(&err);
    }
    let bytes = match axum::body::to_bytes(body, (harness_docker_containers::archive::ARCHIVE_CAP + 1) as usize).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return bad_request(&format!(
                "the container archive is unreadable or larger than the {} MiB `docker cp` limit: {err}",
                harness_docker_containers::archive::ARCHIVE_CAP / (1024 * 1024)
            ));
        }
    };
    if bytes.len() > harness_docker_containers::archive::ARCHIVE_CAP {
        return bad_request(&format!(
            "the container archive is larger than the {} MiB `docker cp` limit",
            harness_docker_containers::archive::ARCHIVE_CAP / (1024 * 1024)
        ));
    }
    match admin.manager.archive_in(&workspace.reference, &id, &query.path, &bytes) {
        Ok(()) => StatusCode::OK.into_response(),
        Err(err) => bad_request(&err),
    }
}

/// `GET /containers/{id}/port` — the container's published mappings, the same table
/// `inspect`'s `NetworkSettings.Ports` reports: this workspace's own reservations on its gateway
/// (§13.8). Empty is the true answer for a container that published none, not a stub.
pub(crate) async fn port(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    // The container has to exist: a 404 for an unknown id, exactly as every other per-container route.
    match admin.manager.get(&workspace.reference, &id) {
        Ok(record) => axum::Json(ports_json(&record)).into_response(),
        Err(err) => not_found(&err),
    }
}

/// The container's published ports in Docker's shape (`{"80/tcp": [{"HostIp": …, "HostPort": …}]}`).
///
/// `HostIp` is the **workspace's gateway**, which is where a peer of that workspace reaches the port:
/// nothing is published on the host, and saying `0.0.0.0` here would be a lie about where to connect.
pub(crate) fn ports_json(record: &harness_docker_containers::ContainerRecord) -> serde_json::Value {
    let gateway = record
        .network
        .as_ref()
        .map(|reservation| reservation.gateway.clone())
        .unwrap_or_default();
    let mut ports = serde_json::Map::new();
    for port in &record.ports {
        let bindings = ports.entry(port.container_side()).or_insert_with(|| serde_json::json!([]));
        if let Some(list) = bindings.as_array_mut() {
            list.push(json!({ "HostIp": gateway, "HostPort": port.gateway_port.to_string() }));
        }
    }
    serde_json::Value::Object(ports)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct CreateBody {
    image: Option<String>,
    #[serde(deserialize_with = "null_default")]
    cmd: Vec<String>,
    entrypoint: Option<Vec<String>>,
    #[serde(deserialize_with = "null_default")]
    env: Vec<String>,
    working_dir: Option<String>,
    user: Option<String>,
    hostname: Option<String>,
    tty: bool,
    open_stdin: bool,
    #[serde(deserialize_with = "null_default")]
    labels: BTreeMap<String, String>,
    /// `--expose 80` / the `-p` half of the client's body: what the container says it listens on.
    ///
    /// Refused rather than recorded: nothing here publishes a port yet, and a declaration this build does
    /// not report back (it is not in `inspect`, and nothing acts on it) would be the same silent success a
    /// dropped `PortBindings` is.
    #[serde(deserialize_with = "null_default")]
    exposed_ports: BTreeMap<String, serde_json::Value>,
    /// `--health-cmd`/`--health-interval`/`--no-healthcheck`: Docker puts the check in the container
    /// configuration (not `HostConfig`), with the durations in nanoseconds.
    healthcheck: Option<HealthcheckBody>,
    host_config: HostConfig,
}

/// The `Healthcheck` object a create request carries, in Docker's own shape: `Test`, `Interval`, `Timeout`,
/// `StartPeriod`, `Retries` — capitalised, like every other field of the request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct HealthcheckBody {
    #[serde(default, deserialize_with = "null_default")]
    test: Vec<String>,
    #[serde(default)]
    interval: Option<u64>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    start_period: Option<u64>,
    #[serde(default)]
    retries: Option<u32>,
}

impl HealthcheckBody {
    /// The check a container runs, with Docker's defaults for whatever the client left out.
    fn into_healthcheck(self) -> harness_docker_images::Healthcheck {
        let defaults = harness_docker_images::Healthcheck::default();
        harness_docker_images::Healthcheck {
            test: self.test,
            interval_ns: self.interval.filter(|value| *value > 0).unwrap_or(defaults.interval_ns),
            timeout_ns: self.timeout.filter(|value| *value > 0).unwrap_or(defaults.timeout_ns),
            start_period_ns: self.start_period.unwrap_or(0),
            retries: self.retries.filter(|value| *value > 0).unwrap_or(defaults.retries),
        }
    }
}

/// The `HostConfig` fields a container in a workspace may not have. Everything the container *needs* is
/// in the document we generate, which is why these have no counterpart in `CreateRequest`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct HostConfig {
    memory: Option<u64>,
    nano_cpus: Option<i64>,
    #[serde(deserialize_with = "null_default")]
    binds: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    mounts: Vec<MountBody>,
    privileged: bool,
    network_mode: Option<String>,
    #[serde(deserialize_with = "null_default")]
    cap_add: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    devices: Vec<serde_json::Value>,
    pid_mode: Option<String>,
    ipc_mode: Option<String>,
    userns_mode: Option<String>,
    /// Docker's `--rm`: the container is removed when its process ends, instead of staying as a stopped
    /// container to clean up by hand.
    auto_remove: bool,
    /// `-P`: publish every port the image declares (and every `--expose`d one) at its own number.
    publish_all_ports: bool,
    /// `-p 8080:80`: the client's map of container port → host bindings.
    ///
    /// Read only to be **refused**. A `PortBindings` this build does not parse is dropped by serde, and
    /// `docker run -p 8080:80 …` then created a container that published nothing, said nothing and exited
    /// 0 — the silent success this API's contract rules out. Until the workspace-network mappings land
    /// (§13.8), asking for one is a sentence.
    #[serde(deserialize_with = "null_default")]
    port_bindings: BTreeMap<String, Vec<serde_json::Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct MountBody {
    #[serde(deserialize_with = "null_default")]
    source: String,
    #[serde(deserialize_with = "null_default")]
    target: String,
    #[serde(default, rename = "Type")]
    kind: String,
    /// `--mount …,readonly` (the API's `ReadOnly`), which the PascalCase rename gives us for free.
    #[serde(deserialize_with = "null_default")]
    read_only: bool,
}

/// What a create request said, split into the request we can honour and the sentences that refuse what
/// we cannot. This is the parsing the policy deliberately does not do.
pub(crate) struct ParsedCreate {
    request: CreateRequest,
    /// The image reference the body named, kept beside the request because `CreateRequest` carries no
    /// image: the manager is given the document the reference resolved to.
    image: Option<String>,
    /// `-P`: what the image **declares** it listens on is merged in by the caller, which is where the
    /// image document is known.
    publish_all: bool,
    refused: Vec<String>,
}

/// A port as a client writes it in a mapping key: `80` or `80/tcp`.
///
/// The protocol comes back lowercased, because Docker's keys are (`HostConfig.PortBindings` matches
/// `ExposedPorts` exactly, and a client that wrote `80/TCP` would otherwise be a key nobody finds).
pub(crate) fn port_key(key: &str) -> Option<(u16, String)> {
    let (port, protocol) = match key.split_once('/') {
        Some((port, protocol)) => (port, protocol.to_ascii_lowercase()),
        None => (key, "tcp".to_string()),
    };
    let port = port.trim().parse::<u16>().ok().filter(|port| *port > 0)?;
    Some((port, protocol))
}

/// The refusal for a protocol this build cannot publish, or `None` when it can.
pub(crate) fn unsupported_protocol(container_port: u16, protocol: &str) -> Option<String> {
    match protocol {
        "tcp" => None,
        "udp" => Some(format!(
            "publishing {container_port}/udp is not served yet: a UDP datagram can be fragmented, and a              fragment carries no port to translate, so this build publishes TCP only"
        )),
        other => Some(format!("'{other}' is not a protocol this build knows: write `tcp` (or `udp`, which is refused)")),
    }
}

pub(crate) fn parse_create(
    name: String,
    body: CreateBody,
    workspace_root: &std::path::Path,
    unrestricted_binds: bool,
) -> ParsedCreate {
    let mut refused = Vec::new();
    let image = body.image.clone();
    let host = body.host_config;

    // `-p`: the ports published on the **workspace's gateway** (§13.8). The mapping is a reservation in
    // the workspace's own table, so a duplicate is refused when the container is created — naming the
    // container that holds the number — and two workspaces may use the same number because the networks
    // are isolated. A **host IP** is meaningless here: the port lives on the gateway, not on the host.
    let mut ports = Vec::new();
    for (key, bindings) in &host.port_bindings {
        let Some((container_port, protocol)) = port_key(key) else {
            refused.push(format!("'{key}' is not a port: write it as `80` or `80/tcp`"));
            continue;
        };
        if let Some(sentence) = unsupported_protocol(container_port, &protocol) {
            refused.push(sentence);
            continue;
        }
        if bindings.is_empty() {
            // `-p 80` with no other side: the gateway carries the container's own number.
            ports.push(harness_docker_containers::PortMapping {
                protocol: protocol.clone(),
                gateway_port: container_port,
                container_port,
            });
            continue;
        }
        for binding in bindings {
            let host_ip = binding.get("HostIp").and_then(|value| value.as_str()).unwrap_or_default();
            if !host_ip.is_empty() {
                refused.push(format!(
                    "the host IP '{host_ip}' is not used: a container's port is published on the \
                     **workspace's gateway**, which the workspace's own peers reach"
                ));
                continue;
            }
            let host_port = binding.get("HostPort").and_then(|value| value.as_str()).unwrap_or_default();
            // An empty or `0` host side means the container's own number: this build does not hand out
            // ephemeral ports, so the number is the one the caller can predict.
            let gateway_port = match host_port.trim() {
                "" | "0" => container_port,
                text => match text.parse::<u16>() {
                    Ok(port) if port > 0 => port,
                    _ => {
                        refused.push(format!("'{text}' is not a port number"));
                        continue;
                    }
                },
            };
            ports.push(harness_docker_containers::PortMapping {
                protocol: protocol.clone(),
                gateway_port,
                container_port,
            });
        }
    }
    // `--expose`: a **declaration** (Docker publishes nothing for it on its own). It is reported, and it
    // is what `-P` publishes; a key that is not a port is refused rather than dropped.
    let mut declared = Vec::new();
    for key in body.exposed_ports.keys() {
        match port_key(key) {
            Some((port, protocol)) => {
                if let Some(sentence) = unsupported_protocol(port, &protocol) {
                    refused.push(sentence);
                    continue;
                }
                declared.push(format!("{port}/{protocol}"));
            }
            None => refused.push(format!("'{key}' is not a port: write it as `80` or `80/tcp`")),
        }
    }
    let publish_all = host.publish_all_ports;

    if host.privileged {
        refused.push(
            "HostConfig.Privileged is not available: a container in a workspace sandbox runs unprivileged, with only the \
             capabilities its own user namespace grants"
                .to_string(),
        );
    }
    if host.network_mode.as_deref() == Some("host") {
        refused.push(
            "NetworkMode host is not available: a container joins the workspace's own network, where its peers are the \
             workspace's machines and commands"
                .to_string(),
        );
    }
    if !host.cap_add.is_empty() {
        refused.push(format!(
            "added capabilities ({}) are not available in a workspace sandbox; the container has the capabilities its user \
             namespace grants and nothing more",
            host.cap_add.join(", ")
        ));
    }
    if !host.devices.is_empty() {
        refused.push("host devices are not available in a workspace sandbox".to_string());
    }
    for (mode, what) in [(&host.pid_mode, "PidMode"), (&host.ipc_mode, "IpcMode"), (&host.userns_mode, "UsernsMode")] {
        if mode.as_deref() == Some("host") {
            refused.push(format!("{what} host is not available: the container gets its own namespace"));
        }
    }

    // `-v` and `--mount`: a **named volume** (`-v data:/data`) or a **path bind** (`-v ./project:/project`,
    // or an absolute path inside the workspace). **Docker's own rule** decides which: a source with a `/`
    // is a path, one without is a volume name. A path is checked here — `PathBind::checked` canonicalises
    // both sides and refuses anything outside the workspace, the reserved admin workspace excepted — and a
    // violation is a refusal sentence, never a silently dropped mount.
    let mut volumes = Vec::new();
    let mut binds = Vec::new();
    for entry in &host.binds {
        let parts: Vec<&str> = entry.split(':').collect();
        let (source, path, read_only) = match parts.as_slice() {
            [] => continue,
            [_] => {
                refused.push(format!(
                    "the volume '{entry}' names no destination inside the container; write it as \
                     `-v <source>:<path>`"
                ));
                continue;
            }
            [source, path] => (*source, *path, false),
            [source, path, mode] => match *mode {
                "ro" => (*source, *path, true),
                "rw" => (*source, *path, false),
                other => {
                    refused.push(format!(
                        "'{other}' is not a volume mode: write `ro` (the container may only read it) or `rw`"
                    ));
                    continue;
                }
            },
            [.., extra] => {
                refused.push(format!("'{entry}' has more than one mode ('{extra}')"));
                continue;
            }
        };
        if source.is_empty() {
            refused.push(format!("the volume '{entry}' names no source; write it as `-v <source>:<path>`"));
            continue;
        }
        add_volume_or_bind(source, path, read_only, workspace_root, unrestricted_binds, &mut volumes, &mut binds, &mut refused);
    }
    for mount in &host.mounts {
        match mount.kind.as_str() {
            "volume" => {
                if valid_volume_name(&mount.source) {
                    volumes.push(VolumeMount {
                        name: mount.source.clone(),
                        path: mount.target.clone(),
                        copy_image_contents: false,
                    });
                } else {
                    refused.push(volume_name_sentence(&mount.source));
                }
            }
            "bind" => add_volume_or_bind(
                &mount.source,
                &mount.target,
                mount.read_only,
                workspace_root,
                unrestricted_binds,
                &mut volumes,
                &mut binds,
                &mut refused,
            ),
            other => refused.push(format!(
                "`--mount type={other}` is not available: this deployment mounts named volumes (`type=volume`) \
                 and paths inside the workspace (`type=bind`)"
            )),
        }
    }

    ParsedCreate {
        request: CreateRequest {
            binds,
            name,
            session: None,
            entrypoint: body.entrypoint,
            command: body.cmd,
            env: body.env,
            workdir: body.working_dir.filter(|workdir| !workdir.is_empty()),
            user: body.user.filter(|user| !user.is_empty()),
            hostname: body.hostname.filter(|hostname| !hostname.is_empty()),
            volumes,
            ports,
            exposed_ports: declared,
            labels: body.labels,
            tty: body.tty,
            stdin_open: body.open_stdin,
            // The client's check wins over the image's; `--no-healthcheck` arrives as `Test: ["NONE"]`
            // and disables one the image declared.
            healthcheck: body.healthcheck.map(HealthcheckBody::into_healthcheck),
            memory_limit: host.memory.filter(|memory| *memory > 0),
            // The API takes billionths of a core; the OCI document wants cores.
            cpu_limit: host.nano_cpus.filter(|nanos| *nanos > 0).map(|nanos| nanos as f64 / 1_000_000_000.0),
            auto_remove: host.auto_remove,
        },
        image,
        publish_all,
        refused,
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateQuery {
    name: Option<String>,
}

/// The name prefix buildx gives the **builder container** it boots for its `docker-container` driver
/// (`buildx_buildkit_<builder>0`).
///
/// That container is upstream BuildKit asking for the very things a workspace container may never have
/// (`Privileged`, unconfined security options, devices, host mounts), so it can never run here — and it
/// is where a plain `docker build` lands when the daemon does not answer BuildKit's `/grpc` session
/// (`/_ping` says `Builder-Version: 1`, `specs/buildkit-support.md` §4.4). buildx pulls its builder
/// image, calls `GET /containers/buildx_buildkit_<name>0/json` (which used to answer a bare
/// *"no container … is in this workspace"*) and then tries to create it. Naming the prefix is what
/// turns that dead end into the two answers that do work.
const BUILDX_BUILDER_PREFIX: &str = "buildx_buildkit_";

/// The buildx builder name inside the container name buildx uses for it
/// (`buildx_buildkit_<builder>0` — node 0 of that builder), so the refusal can name the builder the
/// operator has to clear. `None` when the name is the prefix and nothing else.
fn buildx_builder_name(container: &str) -> Option<&str> {
    container
        .strip_prefix(BUILDX_BUILDER_PREFIX)?
        .strip_suffix('0')
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod buildx_name_tests {
    use super::buildx_builder_name;

    /// The builder's own name, out of the container name buildx uses for it — so the refusal can say
    /// `docker buildx rm <name>` instead of `<name>`, so the operator is told the one command that
    /// works for *their* builder — measured: a docker context's own builder answers
    /// `context builder cannot be removed, run \`docker context rm <context>\``.
    #[test]
    fn the_builder_name_comes_out_of_the_builder_container_name() {
        assert_eq!(buildx_builder_name("buildx_buildkit_harness0"), Some("harness"));
        assert_eq!(buildx_builder_name("buildx_buildkit_harness-ws0"), Some("harness-ws"));
        // A builder whose own name ends in `0`: only the node suffix is stripped.
        assert_eq!(buildx_builder_name("buildx_buildkit_probe-00"), Some("probe-0"));
        assert_eq!(buildx_builder_name("buildx_buildkit_"), None, "nothing but the prefix");
        assert_eq!(buildx_builder_name("buildx_buildkit_0"), None, "no name at all");
        assert_eq!(buildx_builder_name("ordinary"), None, "not a buildx builder");
    }
}

/// Route one `-v`/`--mount` source: a **path** (it contains a `/`) becomes a checked [`PathBind`], a
/// **name** becomes a named volume. The sentence that refuses a bad one lands in `refused`, which the
/// policy answers on every surface — so a request nobody can honour is never answered with "created".
#[allow(clippy::too_many_arguments)]
fn add_volume_or_bind(
    source: &str,
    path: &str,
    read_only: bool,
    workspace_root: &std::path::Path,
    unrestricted: bool,
    volumes: &mut Vec<VolumeMount>,
    binds: &mut Vec<harness_docker_containers::spec::PathBind>,
    refused: &mut Vec<String>,
) {
    if source.contains('/') {
        match harness_docker_containers::spec::PathBind::checked(workspace_root, source, path, read_only, unrestricted)
        {
            Ok(bind) => binds.push(bind),
            Err(sentence) => refused.push(sentence),
        }
        return;
    }
    if valid_volume_name(source) {
        volumes.push(VolumeMount { name: source.to_string(), path: path.to_string(), copy_image_contents: false });
    } else {
        refused.push(volume_name_sentence(source));
    }
}

/// Docker's own rule for a named volume: a letter or digit, then letters, digits, `_`, `.` and `-`. A
/// name that fails it is refused rather than joined onto the volume root — `-v ../../etc:/x` used to
/// become a directory *outside* the workspace.
fn valid_volume_name(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    characters.all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-'))
}

fn volume_name_sentence(name: &str) -> String {
    format!(
        "'{name}' is not a volume name: a name starts with a letter or digit and uses letters, digits, `_`, \
         `.` and `-`; a **path** starts with `/` or `./` (or contains a `/`)"
    )
}

/// The sentence a buildx builder container gets, in the place the `docker build` that booted it reads.
///
/// `pub(crate)` because the **pull** route refuses buildx's own builder image with the same words
/// (there is no point downloading an image whose only use is a container this deployment never runs).
pub(crate) fn buildx_builder_sentence() -> String {
    buildx_builder_sentence_for(None)
}

/// The same sentence, naming the builder that booted it when the request says which one it is.
///
/// **Why buildx is here at all — measured.** buildx picks a driver from the daemon's own answer: a
/// `/_ping` saying `Builder-Version: 2` gets the **`docker`** driver, which is this API's BuildKit path
/// (the workspace's rootless `buildkitd`, `specs/buildkit-support.md` §4), and a `Builder-Version: 1`
/// — or a builder the operator selected — gets **`docker-container`**, which boots its own privileged
/// BuildKit container through this API. So the sentence has to say both halves: which builder is being
/// booted, and that a plain `docker build` needs no builder once the daemon advertises 2.
pub(crate) fn buildx_builder_sentence_for(builder: Option<&str>) -> String {
    let whose = match builder {
        Some(builder) => format!("the buildx builder '{builder}'"),
        None => "the buildx builder you selected".to_string(),
    };
    format!(
        "a `docker build` is booting a buildx *builder container* through this API ({whose}, \
         docker-container driver) — the harness never runs that container: it asks for `Privileged`, \
         unconfined security options, devices and host mounts, and it is not needed. BuildKit is served \
         by this API itself: when `/_ping` answers `Builder-Version: 2` (the default, `--buildkit`), a \
         plain `docker build -f <Dockerfile> .` uses the workspace's own rootless `buildkitd` with **no \
         builder at all**. `docker buildx ls` shows which builder is current (`*`) and which driver it \
         has: a builder you **created** can be removed with `docker buildx rm {name}` (a docker \
         *context's own* builder cannot — buildx answers `run docker context rm <context>`), and \
         `BUILDX_BUILDER` should be unset if it is set. When it is the *context's own* builder that \
         reports `docker-container`, the harness behind it is answering `Builder-Version: 1` — start it \
         with BuildKit on (`--buildkit`, the default; `RDH_BUILDKIT=true`, `buildkit: true`) and the \
         driver becomes `docker` on the very next command, with no builder involved. To use a builder \
         explicitly, start the workspace's daemon with `POST /api/workspaces/<id>/buildkit` (the \
         Containers tab's *Start the builder*) and paste the `docker buildx create --driver remote \
         --driver-opt default-load=true …` line it prints.",
        name = builder.unwrap_or("<name>"),
    )
}

pub(crate) async fn create(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Query(query): Query<CreateQuery>,
    body: String,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let body: CreateBody = match serde_json::from_str(if body.trim().is_empty() { "{}" } else { &body }) {
        Ok(body) => body,
        Err(err) => return bad_request(&format!("the create request is not valid JSON: {err}")),
    };
    let name = match query.name.as_deref() {
        Some(name) => match normalize_name(name) {
            Ok(name) => name,
            Err(err) => return bad_request(&err),
        },
        None => generated_name(),
    };
    // Before the image is resolved or unpacked: buildx's builder container is the one container this
    // deployment will never run, and the caller needs the way forward rather than a policy sentence
    // about `Privileged` (or an unpack of an image that would never be used).
    if name.starts_with(BUILDX_BUILDER_PREFIX) {
        return not_implemented(&buildx_builder_sentence_for(buildx_builder_name(&name)));
    }
    let parsed = parse_create(
        name.clone(),
        body,
        &workspace.reference.root,
        admin.binds_may_leave_the_workspace(),
    );
    if parsed.image.is_none() {
        // A create with no image is a malformed request rather than something the workspace may not do,
        // and the client should be told which field is missing rather than who to ask.
        return bad_request("a container needs an image, and this create request named none");
    }
    // The image the request names is resolved **before** the policy, because "is this image allowed"
    // is a question about a digest and a tag can move.
    let (reference, digest) = match parsed.request_image() {
        // The selector may be a digest (`docker run sha256:<hex>`) or a tag; `resolve_selector` knows
        // which, because the text says so.
        Some(image) => match admin.manager.store().resolve_selector(&image) {
            Ok(digest) => (Some(image), digest),
            Err(err) => return bad_request(&err),
        },
        None => (None, None),
    };
    let action = Action::Create { image: reference.clone(), digest: digest.clone(), refused: parsed.refused.clone() };
    if let Err(response) = admin.judge(&workspace, &action) {
        return response;
    }
    let image = match digest {
        Some(digest) => match admin.manager.store().get_image(&digest) {
            Ok(image) => image,
            Err(err) => return internal(&err),
        },
        None => return bad_request("a container needs an image"),
    };
    // What the image **declares** it listens on is only known here, where the document is: Docker merges
    // `EXPOSE` with the create's `ExposedPorts` (and the container ports a `-p` named) into the
    // container's own list, and `-P` publishes that whole list at each port's own number.
    let mut request = parsed.request;
    let mut declared = image.config_body.exposed_ports.clone();
    declared.extend(request.exposed_ports.iter().cloned());
    declared.extend(request.ports.iter().map(|port| port.container_side()));
    declared.sort();
    declared.dedup();
    if parsed.publish_all {
        for key in &declared {
            let Some((port, protocol)) = port_key(key) else { continue };
            if unsupported_protocol(port, &protocol).is_some() {
                // The declaration was already refused when it arrived (a `udp` `EXPOSE` from the image is
                // the image's own business); `-P` simply does not publish it.
                continue;
            }
            // `-P` publishes at the container's own number: this build hands out no ephemeral ports, so
            // the number is one the caller can predict — and a workspace that already has it is refused
            // when the manager publishes, naming the container that holds it.
            request.ports.push(harness_docker_containers::PortMapping {
                protocol,
                gateway_port: port,
                container_port: port,
            });
        }
    }
    request.ports.sort_by_key(|port| (port.gateway_port, port.container_port));
    request.ports.dedup();
    request.exposed_ports = declared;
    // **Off the runtime's workers.** A create unpacks an image, lays out a bundle and writes files, and a
    // container's own start can wait on the kernel: a synchronous call here blocks whichever worker is
    // holding the runtime's I/O driver, and the whole API stops answering (measured: the second container
    // of a workspace hung the harness, `_ping` included).
    let manager = admin.manager.clone();
    let reference = workspace.reference.clone();
    let answer = tokio::task::spawn_blocking(move || manager.create(&reference, &image, &request)).await;
    match answer {
        Ok(Ok(record)) => (StatusCode::CREATED, axum::Json(json!({ "Id": record.id, "Warnings": [] }))).into_response(),
        Ok(Err(err)) => conflict(&err),
        Err(err) => internal(&format!("the create task failed: {err}")),
    }
}

impl ParsedCreate {
    /// The image the request named, if any.
    fn request_image(&self) -> Option<String> {
        // `CreateRequest` carries no image (the manager takes the document), so the body's own field is
        // kept beside it for the policy. This is the one place the two are joined.
        self.image.clone()
    }
}

pub(crate) async fn inspect(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    // buildx's boot **starts here**: it asks whether its builder container exists, and a bare "no such
    // container" is exactly what makes it try to create one. Answering the prefix with the real guidance
    // is what makes `docker build` fail with a sentence instead of *"no container 'buildx_buildkit_…' is
    // in this workspace"*.
    if id.starts_with(BUILDX_BUILDER_PREFIX) {
        return not_implemented(&buildx_builder_sentence_for(buildx_builder_name(&id)));
    }
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    match admin.manager.get(&workspace.reference, &id) {
        Ok(record) => axum::Json(inspect_json(&record)).into_response(),
        Err(err) => not_found(&err),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct AttachQuery {
    /// `stream=1` keeps the connection open until the container ends; without it the answer is what the
    /// container has said so far.
    #[serde(default, deserialize_with = "one_or_many")]
    stream: Vec<String>,
    /// Which streams the client wants. A container's output is **one** file here (stdout and stderr
    /// together, §9.2), so asking for one of them gets what both wrote, exactly as `docker logs` does;
    /// asking for neither gets nothing.
    #[serde(default, deserialize_with = "one_or_many")]
    stdout: Vec<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    stderr: Vec<String>,
    /// Writing to the container (`docker attach -i`, `docker run -i`). Accepted for a container created
    /// with its stdin open; refused by name for one that was not.
    #[serde(default, deserialize_with = "one_or_many")]
    stdin: Vec<String>,
    /// `logs=1` sends what the container has already written before following it.
    #[serde(default, deserialize_with = "one_or_many")]
    logs: Vec<String>,
}

/// `POST /containers/{id}/attach` — the client's side of a container's stdio: what a plain `docker run`
/// (without `-d`) does between the create and the start, and what `docker start -a` does after one.
///
/// The answer is the container's **own output**, taken from its log (`§9.2` — one file, stdout and
/// stderr together). The connection is upgraded the way the client asks (`Upgrade: tcp`) and stays open
/// until the container ends, which is what makes a non-detached `docker run` return when its command
/// does; the backlog is sent first when the client asked for `logs=1`. A container created with a
/// terminal gets the bytes as they are and one without gets Docker's multiplexed framing, which is the
/// same decision `docker logs` makes and the one the client reads.
///
/// `stdin=1` is served for a container created with `-i`/`-t`: the client's bytes are pumped into the
/// container's own stdin (a pty master for a terminal, a pipe otherwise). A container created without
/// stdin has nowhere for them to go, and that is a sentence naming the create flag.
pub(crate) async fn attach(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<String>,
    Query(query): Query<AttachQuery>,
    request: axum::extract::Request,
) -> Response {
    let workspace = match admin.workspace_for(request.headers()) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Attach { id: id.clone() }) {
        return response;
    }
    // The query's booleans: absent means "yes" for the streams a client always asks for, and `0` is the
    // way either of them is turned off.
    let asked = |values: &[String]| !values.iter().any(|value| !truthy(value));
    let from_start = query.logs.iter().any(|value| truthy(value));
    let keep_open = query.stream.iter().any(|value| truthy(value));
    let wants_stdin = query.stdin.iter().any(|value| truthy(value));
    let record = match admin.manager.get(&workspace.reference, &id) {
        Ok(record) => record,
        Err(err) => return not_found(&err),
    };
    // A container that was not created with stdin has nowhere for the client's bytes to go. That is the
    // create flag's fault, and the sentence says so rather than the old blanket "stdin is closed": a
    // container created with `-i`/`-t` is served below.
    if wants_stdin && !(record.tty || record.stdin_open) {
        return bad_request(&format!(
            "container '{}' was not created with its stdin open, so there is nowhere for attached input to go: \
             create it with `-i`/`-t`, or write with `docker exec -i`",
            record.name
        ));
    }
    let (mut parts, _body) = request.into_parts();
    let upgrade = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();

    if !asked(&query.stdout) && !asked(&query.stderr) && !wants_stdin {
        return (StatusCode::OK, [("content-type", "application/vnd.docker.raw-stream")], Vec::new()).into_response();
    }
    if upgrade.is_none() {
        // A stream without the upgrade is a promise this transport cannot keep: an attach that waited
        // would hold an ordinary request open for as long as the container runs. The client that streams
        // is the one that asked for the upgrade, so this is a sentence rather than a hang.
        if keep_open || wants_stdin {
            return bad_request(
                "an attach that streams needs the connection upgrade the Docker client asks for (`Upgrade: tcp`); \
                 without it, only the output so far can be sent",
            );
        }
        let text = fs::read(record.bundle.join("log")).unwrap_or_default();
        let body = if record.tty { text } else { frames(1, &text) };
        return (StatusCode::OK, [("content-type", "application/vnd.docker.raw-stream")], body).into_response();
    }

    follow_attach(admin, workspace.reference, record, from_start, keep_open, wants_stdin, upgrade.expect("the upgrade"))
}

/// Answer an `attach` that upgraded: `101`, then the container's own output until it ends — and, when
/// the client asked to write, its stdin until the connection does.
pub(crate) fn follow_attach(
    admin: Arc<Admin>,
    workspace: WorkspaceRef,
    record: harness_docker_containers::ContainerRecord,
    from_start: bool,
    keep_open: bool,
    stdin: bool,
    upgrade: hyper::upgrade::OnUpgrade,
) -> Response {
    tokio::spawn(async move {
        let upgraded = match upgrade.await {
            Ok(upgraded) => upgraded,
            Err(err) => {
                harness_log::warn("harness-docker-admin", format!("the attach connection never upgraded: {err}"));
                return;
            }
        };
        use tokio::io::AsyncWriteExt as _;
        // The connection is duplex when the client writes, so it is split rather than held whole.
        let (mut from_client, mut to_client) = tokio::io::split(hyper_util::rt::TokioIo::new(upgraded));
        let tty = record.tty;
        // The client's bytes are the container's stdin. `docker run -i` attaches **before** it starts the
        // container, so the writer may not exist yet: wait for it (or for the container to be gone),
        // then copy until the client's end closes. A pty accepts bytes the same way a pipe does.
        let input = if stdin {
            let manager = admin.manager.clone();
            let reference = workspace.clone();
            let container = record.id.clone();
            Some(tokio::spawn(async move {
                let handle = loop {
                    match manager.stdio_input(&reference, &container) {
                        Ok(Some(handle)) => break Some(handle),
                        // Created or running with no stdio yet: the start has not landed.
                        Ok(None) => {}
                        // The container is gone (removed): there will never be a stdin to write.
                        Err(_) => break None,
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                };
                let Some(handle) = handle else { return };
                let file = {
                    let guard = handle.lock().expect("the container stdio");
                    guard.input.try_clone()
                };
                let Ok(file) = file else { return };
                let mut writer = tokio::fs::File::from_std(file);
                let _ = tokio::io::copy(&mut from_client, &mut writer).await;
                let _ = writer.flush().await;
            }))
        } else {
            None
        };
        // The output is the container's **log**, which the manager feeds from the terminal master for a
        // tty container and the helper feeds directly otherwise. Opening the log **once and holding it**
        // means a container that removes itself (`--rm`) still has its last words delivered: the removal
        // unlinks the bundle, and an open handle reads on.
        let mut log = fs::File::open(record.bundle.join("log")).ok();
        // `logs=0` means "from now on": the bytes the container has already written are skipped, and the
        // offset is taken once so a later write does not move it.
        let mut offset = if from_start {
            0
        } else {
            log.as_ref().and_then(|file| file.metadata().ok()).map(|meta| meta.len()).unwrap_or(0)
        };
        loop {
            let (bytes, next) = log_since(&mut log, offset);
            offset = next;
            if !bytes.is_empty() {
                let framed = if tty { bytes } else { frames(1, &bytes) };
                if to_client.write_all(&framed).await.is_err() || to_client.flush().await.is_err() {
                    break;
                }
            }
            // The container is done when its record says so — or when it is gone, which is what the
            // start-up sweep and `docker rm` leave behind.
            let ended = match harness_docker_containers::ContainerRecord::read(&record.bundle) {
                Ok(current) => !matches!(
                    current.status,
                    harness_docker_containers::Status::Created | harness_docker_containers::Status::Running
                ),
                Err(_) => true,
            };
            if ended {
                // Whatever was written between that read and the status is still the container's output.
                let (rest, _) = log_since(&mut log, offset);
                if !rest.is_empty() {
                    let framed = if tty { rest } else { frames(1, &rest) };
                    let _ = to_client.write_all(&framed).await;
                }
                break;
            }
            if !keep_open {
                break;
            }
            // The log is a file the container writes directly, so following it is a read rather than a
            // subscription: this is the interval that decides how much a client waits to see a line.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if let Some(input) = input {
            input.abort();
        }
        let _ = to_client.shutdown().await;
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "tcp")
        .header("content-type", "application/vnd.docker.raw-stream")
        .body(Body::empty())
        .unwrap_or_else(|err| internal(&format!("cannot answer the upgrade: {err}")))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ContainerResizeQuery {
    #[serde(default)]
    h: Option<u16>,
    #[serde(default)]
    w: Option<u16>,
}

/// `POST /containers/{id}/resize?h=&w=` — the terminal's size, which `docker run -it` sends when the
/// window changes (and once at start-up).
///
/// The manager holds the pty master, so the size is applied directly (`TIOCSWINSZ`). A container with
/// `-i` and no `-t` has a pipe rather than a terminal; resizing a pipe is a no-op, not an error, which is
/// what the client that resizes a container it did not give a terminal expects.
pub(crate) async fn resize(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ContainerResizeQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    let rows = query.h.unwrap_or(24);
    let columns = query.w.unwrap_or(80);
    match admin.manager.resize(&workspace.reference, &id, rows, columns) {
        Ok(_) => StatusCode::OK.into_response(),
        Err(err) => not_found(&err),
    }
}

pub(crate) async fn start(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Start { id: id.clone() }) {
        return response;
    }
    let manager = admin.manager.clone();
    let reference = workspace.reference.clone();
    let started = match tokio::task::spawn_blocking({
        let manager = manager.clone();
        let reference = reference.clone();
        let id = id.clone();
        move || manager.start(&reference, &id)
    })
    .await
    {
        Ok(started) => started,
        Err(err) => return internal(&format!("the start task failed: {err}")),
    };
    match started {
        Ok(record) => {
            // The container's process is reaped by a task of its own, so the API's answer is immediate
            // and the record's exit status is written when it happens — what `docker ps` then reads.
            let id = record.id.clone();
            tokio::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || manager.wait_for(&reference, &id, None)).await;
            });
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => conflict(&err),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct StopQuery {
    t: Option<String>,
}

pub(crate) async fn stop(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>, Query(query): Query<StopQuery>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Stop { id: id.clone() }) {
        return response;
    }
    let grace = match query.t.as_deref() {
        None => DEFAULT_STOP_GRACE,
        Some(seconds) => match seconds.parse::<u64>() {
            Ok(seconds) => Duration::from_secs(seconds),
            Err(_) => return bad_request(&format!("'{seconds}' is not a number of seconds")),
        },
    };
    // A stop waits out the grace period (and a kill waits for the process), so it belongs on a blocking
    // thread like every other call that can sit in the kernel.
    let manager = admin.manager.clone();
    let reference = workspace.reference.clone();
    match tokio::task::spawn_blocking(move || manager.stop(&reference, &id, grace)).await {
        Ok(Ok(_)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(err)) => not_found(&err),
        Err(err) => internal(&format!("the stop task failed: {err}")),
    }
}

pub(crate) async fn kill(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    // A kill is a stop with no grace period at all, which is what the client asked for.
    stop(State(admin), headers, Path(id), Query(StopQuery { t: Some("0".to_string()) })).await
}

pub(crate) async fn restart(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Stop { id: id.clone() }) {
        return response;
    }
    let manager = admin.manager.clone();
    let reference = workspace.reference.clone();
    match tokio::task::spawn_blocking(move || {
        manager.stop(&reference, &id, DEFAULT_STOP_GRACE)?;
        manager.start(&reference, &id).map(|_| ())
    })
    .await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(err)) => conflict(&err),
        Err(err) => internal(&format!("the restart task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct WaitQuery {
    /// Docker's `condition`: `not-running` (what `docker wait` sends) answers a container that is not
    /// running **now**, `next-exit` (what `docker run` sends) waits for the next run to end, and `removed`
    /// (what `docker run --rm` sends) waits until it is gone.
    #[serde(default, deserialize_with = "one_or_many")]
    condition: Vec<String>,
}

/// `POST /containers/{id}/wait` — the exit status, answered when there is one.
///
/// Two things make this fit the client rather than a plain blocking handler. **The answer is
/// acknowledged before the container ends** (the response head goes out at once and the body carries the
/// JSON when the status is known): since API 1.30 the client's `ContainerWait` *blocks until the request
/// is acknowledged* precisely so that `docker run` can set its wait up **before** it starts the container
/// — a handler that only answered at the end would deadlock the CLI, and one that answered a
/// not-yet-started container with the empty record's `StatusCode: 0` made `docker run` report success for
/// a command that exited 7 (both measured). And the answer comes from the **record and the event bus**
/// rather than a second `waitpid`: the container's exit is reaped once, by the start-up's own reaper or
/// by a stop, and a concurrent second wait would take the status away from it (`ECHILD`).
pub(crate) async fn wait(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<WaitQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    // A container that does not exist is a 404 *now*, not a stream that ends with an error later: the
    // client can act on the status line.
    let record = match admin.manager.get(&workspace.reference, &id) {
        Ok(record) => record,
        Err(err) => return not_found(&err),
    };
    // `docker wait` asks about now; `docker run` asks about the next run, which is why the two differ
    // for a container that has only been created.
    let next_exit = !query.condition.iter().any(|condition| condition == "not-running");
    let manager = admin.manager.clone();
    let reference = workspace.reference.clone();
    // Subscribe **before** the first look at the record, so an exit between the two is not missed.
    let mut events = admin.manager.subscribe();
    let container = record.id.clone();

    let stream = futures::stream::once(async move {
        let answer = wait_for_exit(manager, reference, container, id, next_exit, &mut events).await;
        let body = match answer {
            Ok(code) => json!({ "StatusCode": code, "Error": serde_json::Value::Null }).to_string(),
            Err(err) => json!({ "StatusCode": 125, "Error": { "Message": err } }).to_string(),
        };
        Ok::<_, std::io::Error>(axum::body::Bytes::from(body))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|err| internal(&format!("cannot answer the wait: {err}")))
}

/// The exit status of one container, as the record and the event bus know it.
///
/// The loop is deliberately a **reader**: the exit is reaped once (by the manager's own wait after a
/// start, or by a stop) and this looks for the result. The bus answers the auto-removed case, where the
/// record is gone before the next look — its `die` event carries the code that was recorded on the way
/// out.
pub(crate) async fn wait_for_exit(
    manager: Arc<ContainerManager>,
    reference: WorkspaceRef,
    container: String,
    id: String,
    next_exit: bool,
    events: &mut tokio::sync::broadcast::Receiver<harness_docker_containers::ContainerEvent>,
) -> Result<i32, String> {
    let mut removed_code = None;
    loop {
        match manager.get(&reference, &id) {
            Ok(record) => {
                if !record.status.is_running() {
                    if record.status == harness_docker_containers::Status::Created && next_exit {
                        // It has not run yet: `docker run` asked for the **next** exit, so this waits for
                        // the start that is about to happen rather than answering the empty record.
                    } else {
                        return Ok(record.exit.as_ref().map(|exit| exit.code).unwrap_or(0));
                    }
                }
            }
            // The container is gone: removed with `--rm` after it ended, which the bus has already told
            // us about, or removed by somebody else (then there is nothing left to wait for).
            Err(_) => return Ok(removed_code.unwrap_or(0)),
        }
        // Sleep out the wait, but wake at once for an event about **this** container — a `die` carries
        // the exit code even when the record is about to be removed.
        match tokio::time::timeout(Duration::from_millis(50), events.recv()).await {
            Ok(Ok(event)) if event.id == container => {
                if event.action == "die" {
                    if let Some(code) = event.exit {
                        return Ok(code);
                    }
                }
                if let Some(code) = event.exit {
                    removed_code = Some(code);
                }
            }
            // A lagging subscriber, or nothing yet: the record is read again.
            _ => {}
        }
    }
}

pub(crate) async fn remove(State(admin): State<Arc<Admin>>, headers: HeaderMap, Path(id): Path<String>, Query(query): Query<RemoveQuery>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Remove { id: id.clone() }) {
        return response;
    }
    // Docker's own rule: a running container is not removed without `-f`, because the caller may not
    // have meant to take it down. The manager would stop it for us; the refusal is the API's.
    let remove_volumes = flag(query.v.as_ref());
    if !flag(query.force.as_ref()) {
        if let Ok(record) = admin.manager.get(&workspace.reference, &id) {
            if record.status.is_running() {
                return conflict(&format!(
                    "container '{}' is running; stop it first, or remove it with force (docker rm -f)",
                    record.name
                ));
            }
        }
    }
    let manager = admin.manager.clone();
    let reference = workspace.reference.clone();
    match tokio::task::spawn_blocking(move || manager.remove(&reference, &id, remove_volumes)).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(err)) => not_found(&err),
        Err(err) => internal(&format!("the removal task failed: {err}")),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RemoveQuery {
    /// `?v=1` — remove the volumes the container declared. Read as text because the Docker client writes
    /// its booleans as `1`/`0`, which axum's own `bool` parser refuses (a 400 on a plain `docker rm -v`,
    /// which is exactly the kind of thing a live probe catches and a unit test does not).
    v: Option<String>,
    /// `?force=1` — remove a running container.
    force: Option<String>,
}

/// One container as `docker ps` reads it.
pub(crate) fn container_json(record: &harness_docker_containers::ContainerRecord) -> serde_json::Value {
    json!({
        "Id": record.id,
        "Names": [format!("/{}", record.name)],
        "Image": record.image,
        "ImageID": record.image,
        "Command": record.command.join(" "),
        "Created": unix_seconds(&record.created),
        "State": record.status.as_docker_status(),
        // Docker's own suffix: `Up 3 seconds (healthy)`. Only a **running** container has one — a stopped
        // container shows its exit, and the last verdict stays in `inspect`'s `State.Health`.
        "Status": match record.health.as_ref().filter(|_| record.status.is_running()) {
            Some(health) => format!("{} ({})", record.status_line(), health_suffix(health.status)),
            None => record.status_line(),
        },
        "Labels": {
            "io.harness.container.session": record.session.clone().unwrap_or_default(),
            "io.harness.container.workspace": record.workspace,
        },
        // What `docker ps` prints in its PORTS column: the gateway side is the published number.
        "Ports": record
            .ports
            .iter()
            .map(|port| json!({
                "IP": record.network.as_ref().map(|reservation| reservation.gateway.clone()).unwrap_or_default(),
                "PrivatePort": port.container_port,
                "PublicPort": port.gateway_port,
                "Type": port.protocol,
            }))
            .collect::<Vec<_>>(),
    })
}

/// One container as `docker inspect` reads it.
pub(crate) fn inspect_json(record: &harness_docker_containers::ContainerRecord) -> serde_json::Value {
    let exit = record.exit.clone().unwrap_or(harness_docker_containers::Exit::code(0));
    json!({
        "Id": record.id,
        "Name": format!("/{}", record.name),
        "Created": record.created,
        "Image": record.image,
        "State": {
            "Status": record.status.as_docker_status(),
            "Running": record.status.is_running(),
            "Paused": false,
            "Restarting": false,
            "OOMKilled": exit.oom_killed,
            "Dead": false,
            "Pid": record.pid.unwrap_or(0),
            "ExitCode": exit.code,
            "Error": "",
            "StartedAt": record.started_at.clone().unwrap_or_default(),
            "FinishedAt": record.finished_at.clone().unwrap_or_default(),
            // What `docker inspect --format '{{.State.Health.Status}}'` reads, and what `docker ps`'s
            // `(healthy)` is made of: absent for a container with no check.
            "Health": record.health.as_ref().map(|health| json!({
                "Status": health.status.as_docker_status(),
                "FailingStreak": health.failing_streak,
                "Log": health.log.iter().map(|check| json!({
                    "Start": check.start,
                    "End": check.end,
                    "ExitCode": check.exit_code,
                    "Output": check.output,
                })).collect::<Vec<_>>(),
            })),
        },
        "Config": {
            "Image": record.image,
            "Cmd": record.command,
            "Tty": record.tty,
            // `docker run -i`/`-it`: what `docker inspect` reports as `Config.OpenStdin`, and what decides
            // whether an `attach` that writes is accepted.
            "OpenStdin": record.stdin_open,
            // What `docker stop` sends first: the image's `STOPSIGNAL`, or empty for `SIGTERM`.
            "StopSignal": record.stop_signal.clone().unwrap_or_default(),
            // What the container declares it listens on, which is what `-P` publishes.
            "ExposedPorts": record
                .exposed_ports
                .iter()
                .map(|port| (port.clone(), json!({})))
                .collect::<serde_json::Map<String, serde_json::Value>>(),
            // The check this container runs, whether it came from the image or from `--health-cmd`.
            "Healthcheck": record.healthcheck.as_ref().map(|check| json!({
                "Test": check.test,
                "Interval": check.interval_ns,
                "Timeout": check.timeout_ns,
                "StartPeriod": check.start_period_ns,
                "Retries": check.retries,
            })),
            "Labels": {},
        },
        "HostConfig": { "NetworkMode": "harness" },
        "NetworkSettings": {
            "Networks": match &record.network {
                Some(network) => json!({ "harness": { "IPAddress": network.cidr.split('/').next().unwrap_or_default(), "Gateway": network.gateway } }),
                None => json!({}),
            },
            "Ports": ports_json(record),
        },
    })
}

/// The word Docker puts in `docker ps`'s STATUS for a health state. The **starting** state is spelled
/// `health: starting` there (Docker's own oddity) and plain `starting` in `inspect`.
pub(crate) fn health_suffix(status: harness_docker_containers::HealthStatus) -> String {
    match status {
        harness_docker_containers::HealthStatus::Starting => "health: starting".to_string(),
        other => other.as_docker_status().to_string(),
    }
}

/// An RFC 3339 stamp as the seconds-since-epoch a Docker client reads.
pub(crate) fn unix_seconds(stamp: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(stamp).map(|moment| moment.timestamp()).unwrap_or(0)
}

/// A name for a create that named none, which the Docker client normally supplies itself.
pub(crate) fn generated_name() -> String {
    format!("c-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}
