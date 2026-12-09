//! `GET /info` and the per-container `stats`/`top` readers.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// `GET /info` — what the deployment is, in the shape `docker info` reads.
///
/// Every field is one this harness can answer honestly: the driver is its own (there is no Docker daemon
/// behind it), the counts come from the catalogue and the runtime directory, and the CPU and memory
/// numbers are the host's, which is what a container of it can use.
pub(crate) async fn info(State(admin): State<Arc<Admin>>, headers: HeaderMap) -> Response {
    if let Err(response) = admin.workspace_for(&headers) {
        return response;
    }
    let images = admin.manager.store().list_images().map(|images| images.len()).unwrap_or(0);
    let (containers, running, workspaces) = admin.manager.census().unwrap_or((0, 0, 0));
    axum::Json(json!({
        "ID": format!("harness:{}", admin.manager.store().root().display()),
        "Driver": "harness",
        "ServerVersion": env!("CARGO_PKG_VERSION"),
        "OperatingSystem": "linux",
        "Architecture": harness_docker_images::Platform::host().architecture,
        "Images": images,
        "Containers": containers,
        "ContainersRunning": running,
        "Workspaces": workspaces,
        "DockerRootDir": admin.manager.store().root().display().to_string(),
        "NCPU": std::fs::read_to_string("/proc/cpuinfo").map(|text| text.lines().filter(|line| line.starts_with("processor")).count()).unwrap_or(0),
        "MemTotal": memory_total(),
        "SecurityOptions": ["mutual-tls-admin-port"],
    }))
    .into_response()
}

/// The host's memory in bytes, from `/proc/meminfo` (what a container may use).
pub(crate) fn memory_total() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("MemTotal:"))
                .and_then(|value| value.split_whitespace().next())
                .and_then(|kilobytes| kilobytes.parse::<u64>().ok())
        })
        .map(|kilobytes| kilobytes * 1024)
        .unwrap_or(0)
}

/// The query `docker stats` sends: whether the client wants a stream (`--no-stream` sends `false`) and
/// whether it wants exactly one sample (`one-shot=true`, which `--no-stream` also sets).
#[derive(Debug, Deserialize)]
pub(crate) struct StatsQuery {
    #[serde(default)]
    stream: Option<String>,
    #[serde(default, rename = "one-shot")]
    one_shot: Option<String>,
}

/// `GET /containers/{id}/stats` — `docker stats`: one sample, or a **stream** of them.
///
/// `stream=true` is the CLI's default, so this is a streamed answer: one sample a second on the one
/// connection, each carrying the sample before it as `precpu_stats` — which is what the client divides to
/// show a CPU **rate**. The stream ends when the container does (a stopped container has no cgroup left to
/// read) and, like every other stream here, when the client goes away.
pub(crate) async fn stats(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<StatsQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    let one_shot = query.one_shot.as_deref().map(truthy).unwrap_or(false);
    let streaming = !one_shot && query.stream.as_deref().map(truthy).unwrap_or(false);
    if !streaming {
        return match admin.manager.stats(&workspace.reference, &id) {
            Ok(stats) => axum::Json(one_stats_sample(&stats, None)).into_response(),
            Err(err) => not_found(&err),
        };
    }
    // One sample right away, then one a second, the way the daemon does it: a client that waits a second
    // for the first row would look broken.
    let manager = Arc::clone(&admin.manager);
    let reference = workspace.reference.clone();
    let stream = futures::stream::unfold(
        (manager, reference, id, None::<harness_docker_containers::ContainerStats>, true),
        |(manager, reference, id, previous, first)| async move {
            if !first {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let sampled = {
                let manager = Arc::clone(&manager);
                let reference = reference.clone();
                let id = id.clone();
                tokio::task::spawn_blocking(move || manager.stats(&reference, &id)).await
            };
            match sampled {
                // The container ended (or was removed): the stream ends with it.
                Ok(Err(_)) | Err(_) => None,
                Ok(Ok(stats)) => {
                    let sample = one_stats_sample(&stats, previous.as_ref());
                    let line = format!("{sample}\n");
                    Some((
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(line)),
                        (manager, reference, id, Some(stats), false),
                    ))
                }
            }
        },
    );
    (StatusCode::OK, [("content-type", "application/json")], Body::from_stream(stream)).into_response()
}

/// One `docker stats` sample. `previous` is the sample before it, which is what a **rate** needs: without
/// one (the first sample of a stream, or a one-shot answer) the previous is this sample itself, so a client
/// that divides the two deltas gets 0 — the truth of a single reading rather than a number invented to look
/// busy.
pub(crate) fn one_stats_sample(
    stats: &harness_docker_containers::ContainerStats,
    previous: Option<&harness_docker_containers::ContainerStats>,
) -> serde_json::Value {
    let cpu = |stats: &harness_docker_containers::ContainerStats| {
        json!({
            "cpu_usage": {
                "total_usage": stats.cpu_total_ns,
                "usage_in_usermode": stats.cpu_user_ns,
                "usage_in_kernelmode": stats.cpu_system_ns,
            },
            "system_cpu_usage": stats.system_cpu_ns,
            "online_cpus": stats.online_cpus,
        })
    };
    let precpu = previous.map(cpu).unwrap_or_else(|| cpu(stats));
    json!({
        "read": stats.read,
        "id": stats.id,
        "name": stats.name,
        "memory_stats": { "usage": stats.memory_usage, "limit": stats.memory_limit },
        "pids_stats": { "current": stats.pids },
        "cpu_stats": cpu(stats),
        "precpu_stats": precpu,
    })
}

/// The query `docker top` sends.
#[derive(Debug, Deserialize)]
pub(crate) struct TopQuery {
    /// The `ps` arguments a client may pass; this build runs no `ps`, so a custom set is refused.
    #[serde(default)]
    ps_args: Option<String>,
}

/// `GET /containers/{id}/top` — `docker top`: the processes running inside the container.
pub(crate) async fn top(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<TopQuery>,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    if let Some(args) = query.ps_args.filter(|args| !args.trim().is_empty() && args.trim() != "-ef") {
        return bad_request(&format!(
            "custom `ps` arguments ('{args}') are not implemented yet in this build: the table it returns is the one \
             it has"
        ));
    }
    if let Err(response) = admin.judge(&workspace, &Action::Inspect { id: id.clone() }) {
        return response;
    }
    match admin.manager.processes(&workspace.reference, &id) {
        Ok(rows) => axum::Json(json!({
            "Titles": harness_docker_containers::ProcessRow::titles(),
            "Processes": rows.iter().map(harness_docker_containers::ProcessRow::cells).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(err) => not_found(&err),
    }
}
