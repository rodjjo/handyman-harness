//! The two-step `exec` handshake: create, start, resize, inspect, and the framing its streams are written with.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// The body of `POST /containers/{id}/exec`, in the Docker API's spelling.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct ExecBody {
    #[serde(deserialize_with = "null_default")]
    cmd: Vec<String>,
    /// `docker exec -e NAME=value`, which is how a client adds to the container's own environment.
    #[serde(deserialize_with = "null_default")]
    env: Vec<String>,
    tty: bool,
    attach_stdin: bool,
    attach_stdout: bool,
    attach_stderr: bool,
}

/// `POST /containers/{id}/exec` — create an exec instance (`docker exec`'s first call).
///
/// Nothing runs yet: the answer is the instance's id, and `POST /exec/{id}/start` is what runs it. The
/// **policy** is asked here and again at the start (§6.3/§13.2: `exec` runs a process inside a container
/// the workspace already owns), so a workspace disowned in between is refused rather than obeyed.
pub(crate) async fn exec_create(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: String,
) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let body: ExecBody = match serde_json::from_str(if body.trim().is_empty() { "{}" } else { &body }) {
        Ok(body) => body,
        Err(err) => return bad_request(&format!("the exec request is not valid JSON: {err}")),
    };
    if body.cmd.is_empty() {
        return bad_request("an exec needs a command (`Cmd`): the words to run inside the container");
    }
    if let Err(response) = admin.judge(&workspace, &Action::Exec { id: id.clone() }) {
        return response;
    }
    // The container must exist in **this** workspace (another workspace's is not found), and be running:
    // the answer says which of the two it is.
    let record = match admin.manager.get(&workspace.reference, &id) {
        Ok(record) => record,
        Err(err) => return not_found(&err),
    };
    if !record.status.is_running() {
        return conflict(&format!(
            "container '{}' is {}, so a command cannot be run inside it",
            record.name,
            record.status_line()
        ));
    }
    let exec_id = uuid::Uuid::new_v4().simple().to_string();
    {
        let mut execs = admin.execs.lock().expect("the exec registry");
        // A client that creates thousands of execs should not grow the registry forever: the oldest are
        // dropped (they have finished, or their client has gone).
        if execs.len() >= 256 {
            if let Some(oldest) = execs.keys().next().cloned() {
                execs.remove(&oldest);
            }
        }
        execs.insert(
            exec_id.clone(),
            PendingExec {
                container: record.id.clone(),
                reference: workspace.reference.clone(),
                view: workspace,
                command: body.cmd,
                env: body.env,
                // A pty is the caller's ask; stdin only makes sense with one (the CLI attaches both
                // together for `-it`), and an exec that wants neither is a plain captured command.
                tty: body.tty,
                helper: None,
                exit: None,
                started: false,
            },
        );
    }
    let _ = (body.attach_stdin, body.attach_stdout, body.attach_stderr);
    (StatusCode::CREATED, axum::Json(json!({ "Id": exec_id }))).into_response()
}

/// `POST /exec/{id}/start` — run it (the second call of `docker exec`).
///
/// Without a terminal the answer is the command's own output as a **multiplexed stream** (stdout is
/// stream 1, stderr stream 2), which is what the client reads and then inspects for the exit code. With
/// one, the connection is **upgraded** (`101 Switching Protocols`) and the client's bytes and the pty's
/// bytes flow both ways until the command ends — that is `docker exec -it`.
pub(crate) async fn exec_start(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let upgrade = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();
    let body = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(body) => body,
        Err(err) => return bad_request(&format!("the exec start request could not be read: {err}")),
    };
    let start: serde_json::Value = serde_json::from_slice(if body.is_empty() { b"{}" } else { &body })
        .unwrap_or_else(|_| json!({}));
    let detach = start["Detach"].as_bool().unwrap_or(false);

    // Take the instance out for the run, then put the state back: one `start` per instance.
    let pending = {
        let mut execs = admin.execs.lock().expect("the exec registry");
        match execs.get_mut(&id) {
            None => return not_found(&format!("no exec '{id}' is known; create one with POST /containers/{{id}}/exec")),
            Some(pending) if pending.started => {
                return conflict("that exec has already been started");
            }
            Some(pending) => {
                pending.started = true;
                PendingExec {
                    container: pending.container.clone(),
                    reference: pending.reference.clone(),
                    view: pending.view.clone(),
                    command: pending.command.clone(),
                    env: pending.env.clone(),
                    tty: pending.tty,
                    helper: None,
                    exit: None,
                    started: true,
                }
            }
        }
    };

    // The policy **again**: a workspace whose switch or allow list changed since the create is refused
    // here rather than obeyed, which is what keeping the view was for.
    let resolution = match pending.view.allow.resolve(admin.manager.store()) {
        Ok(resolution) => resolution,
        Err(err) => return internal(&format!("cannot resolve the workspace's allowed images: {err}")),
    };
    match decide(Surface::Workspace, Some(&pending.view), &resolution, &Action::Exec { id: pending.container.clone() }) {
        Decision::Allowed => {}
        Decision::Refused(sentence) => return refusal(&sentence),
    }

    if pending.tty && !admin.manager.supports_tty() {
        return not_implemented(
            "this deployment's container runtime cannot give an exec a terminal: run the command without `-t` \
             (its output is streamed, but it has no pty)",
        );
    }

    // A `docker` client **upgrades the connection for every exec**, not only `-i`/`-it` (its
    // `exec` sets `AttachStdout`/`AttachStderr`, and the client streams): so the command runs with its
    // stdio open and the bytes go down the upgraded connection — framed (stdout 1, stderr 2) without a
    // terminal, raw when the command has a pty.
    if let Some(upgrade) = upgrade {
        return match admin
            .manager
            .exec_stream(&pending.reference, &pending.container, &pending.command, pending.tty, &pending.env)
        {
            Ok(process) => start_streaming(admin.clone(), id, process, upgrade),
            Err(err) => not_found(&err),
        };
    }

    // A client that did **not** ask for an upgrade reads the whole thing in the response body, which is
    // what a plain HTTP client (and this deployment's own tests) does.
    let output = match admin.manager.exec(&pending.reference, &pending.container, &pending.command, &pending.env) {
        Ok(output) => output,
        Err(err) => return not_found(&err),
    };
    let exit = output.exit.code;
    if let Some(entry) = admin.execs.lock().expect("the exec registry").get_mut(&id) {
        entry.exit = Some(exit);
    }
    let _ = detach;
    (
        StatusCode::OK,
        [("content-type", "application/vnd.docker.raw-stream")],
        framed_stream(&output.stdout, &output.stderr),
    )
        .into_response()
}

/// Answer a `start` that upgrades: `101`, and a task pumping the client's bytes into the command and the
/// command's bytes back out.
///
/// The upgrade is what makes `docker exec` work at all — the client always asks for it, and expects the
/// connection to become a stream of the command's output. With a terminal (`-t`) the bytes are the pty's
/// own and go both ways; without one they are **framed** (stdout 1, stderr 2), which is what the client
/// reads to tell the two apart.
pub(crate) fn start_streaming(
    admin: Arc<Admin>,
    exec_id: String,
    mut process: harness_docker_containers::ExecProcess,
    upgrade: hyper::upgrade::OnUpgrade,
) -> Response {
    let helper = process.pid();
    if let Some(entry) = admin.execs.lock().expect("the exec registry").get_mut(&exec_id) {
        entry.helper = helper;
    }
    let registry = admin.clone();
    let exec_for_task = exec_id.clone();
    tokio::spawn(async move {
        let upgraded = match upgrade.await {
            Ok(upgraded) => upgraded,
            Err(err) => {
                harness_log::warn("harness-docker-admin", format!("the exec connection never upgraded: {err}"));
                return;
            }
        };
        let tty = process.tty();
        let (mut from_client, to_client) = tokio::io::split(hyper_util::rt::TokioIo::new(upgraded));
        // The two output streams may be copied at the same time, so the write half is shared.
        let writer = std::sync::Arc::new(tokio::sync::Mutex::new(to_client));
        let mut stdin = process.take_stdin();
        let mut stdout = process.take_stdout();
        let mut stderr = process.take_stderr();

        let to_container = tokio::spawn(async move {
            if let Some(stdin) = stdin.as_mut() {
                // The client's bytes are the command's input, whichever shape it has (a pty or a pipe).
                let _ = tokio::io::copy(&mut from_client, stdin).await;
            }
        });
        let from_stdout = {
            let writer = std::sync::Arc::clone(&writer);
            tokio::spawn(async move {
                let Some(mut stdout) = stdout.take() else { return };
                if tty {
                    // A terminal is one byte stream, and the client reads it as it is.
                    let mut out = writer.lock().await;
                    let _ = tokio::io::copy(&mut stdout, &mut *out).await;
                    let _ = tokio::io::AsyncWriteExt::flush(&mut *out).await;
                } else {
                    let _ = copy_framed(&mut stdout, &writer, 1).await;
                }
            })
        };
        let from_stderr = {
            let writer = std::sync::Arc::clone(&writer);
            tokio::spawn(async move {
                let Some(mut stderr) = stderr.take() else { return };
                if !tty {
                    let _ = copy_framed(&mut stderr, &writer, 2).await;
                }
            })
        };
        // The command's own end is what closes the client's stream: the pipes are done, so the copies
        // finish, and dropping the writer ends the upgraded connection.
        let exit = process.wait().await.map(|exit| exit.code).unwrap_or(-1);
        let _ = from_stdout.await;
        let _ = from_stderr.await;
        to_container.abort();
        drop(writer);
        if let Some(entry) = registry.execs.lock().expect("the exec registry").get_mut(&exec_for_task) {
            entry.exit = Some(exit);
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "tcp")
        .body(axum::body::Body::empty())
        .unwrap_or_else(|err| internal(&format!("cannot answer the upgrade: {err}")))
}

/// `GET /exec/{id}/json` — what the exec is doing: `Running` while it runs, and `ExitCode` afterwards.
pub(crate) async fn exec_inspect(State(admin): State<Arc<Admin>>, Path(id): Path<String>) -> Response {
    let execs = admin.execs.lock().expect("the exec registry");
    let Some(pending) = execs.get(&id) else {
        return not_found(&format!("no exec '{id}' is known"));
    };
    axum::Json(json!({
        "ID": id,
        "Running": pending.exit.is_none(),
        "ExitCode": pending.exit.unwrap_or(0),
        "Pid": pending.helper.unwrap_or(0),
        "ContainerID": pending.container,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ResizeQuery {
    #[serde(default)]
    h: Option<u32>,
    #[serde(default)]
    w: Option<u32>,
}

/// `POST /exec/{id}/resize?h=&w=` — the terminal's size, which `docker exec -it` sends when the window
/// changes.
///
/// A pty's size is applied **inside the container**, by the helper holding it: the size is written to a
/// small file in the bundle and the helper is signalled (`SIGWINCH`), and its relay loop applies the new
/// window. An exec that has already finished answers `200` too — the client that resized it does not need
/// to hear that its window changed a moment too late.
pub(crate) async fn exec_resize(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<String>,
    Query(query): Query<ResizeQuery>,
) -> Response {
    let (helper, bundle) = {
        let execs = admin.execs.lock().expect("the exec registry");
        match execs.get(&id) {
            None => return not_found(&format!("no exec '{id}' is known")),
            Some(pending) => match pending.helper {
                // The bundle is where the helper reads the size from: `<bundle>/exec-<pid>.size`.
                Some(pid) => match admin.manager.get(&pending.reference, &pending.container) {
                    Ok(record) => (pid, record.bundle),
                    Err(err) => return not_found(&err),
                },
                None => (0, std::path::PathBuf::new()),
            },
        }
    };
    if helper == 0 {
        // Nothing to resize: an exec that never got a terminal (or one that has finished).
        return (StatusCode::OK, axum::Json(json!({}))).into_response();
    }
    let (rows, columns) = (query.h.unwrap_or(24), query.w.unwrap_or(80));
    let size = bundle.join(format!("exec-{helper}.size"));
    if let Err(err) = std::fs::write(&size, format!("{rows} {columns}")) {
        harness_log::warn("harness-docker-admin", format!("cannot record the terminal size: {err}"));
    }
    // SAFETY: `kill` with a signal number, on a pid this process started. `SIGWINCH`'s default action is
    // to be ignored, so an exec that is gone costs nothing.
    unsafe { libc::kill(helper as libc::pid_t, libc::SIGWINCH) };
    (StatusCode::OK, axum::Json(json!({}))).into_response()
}

/// Copy one of a command's streams to the client, each chunk **framed** with the stream it came from —
/// which is how a client tells a command's stdout from its stderr on one connection.
pub(crate) async fn copy_framed<R>(
    reader: &mut R,
    writer: &std::sync::Arc<tokio::sync::Mutex<tokio::io::WriteHalf<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>>>>,
    stream: u8,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        let mut out = writer.lock().await;
        out.write_all(&frame(stream, &buffer[..read])).await?;
        out.flush().await?;
    }
}

/// One chunk of a Docker stream, with the stream it belongs to (`1` stdout, `2` stderr).
pub(crate) fn frame(stream: u8, payload: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(payload.len() + 8);
    framed.push(stream);
    framed.extend_from_slice(&[0, 0, 0]);
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(payload);
    framed
}

/// Both of a command's streams, framed the way a client reads a `vnd.docker.raw-stream`.
pub(crate) fn framed_stream(stdout: &str, stderr: &str) -> Vec<u8> {
    let mut framed = Vec::with_capacity(stdout.len() + stderr.len() + 16);
    if !stdout.is_empty() {
        framed.extend_from_slice(&frame(1, stdout.as_bytes()));
    }
    if !stderr.is_empty() {
        framed.extend_from_slice(&frame(2, stderr.as_bytes()));
    }
    framed
}
