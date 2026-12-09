//! The two transports (`specs/feature-sandboxed-containers.md` §6.1).
//!
//! * **The workspace socket** is a unix socket in the container's runtime directory, bound into the
//!   sandbox's `/run` with `DOCKER_HOST` pointing at it, so a `docker` command inside a workspace finds
//!   its own containers and nothing else.
//! * **The admin port** is a TCP listener of its own (never the front-end API's port), serving the same
//!   router with TLS and a **client certificate**: full container control must not be reachable by
//!   anything that cannot present the harness's own certificate. Plain HTTP is never served there.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use tokio_rustls::TlsAcceptor;

/// Where a workspace's container socket lives: `<runtime>/containers/<key>/docker.sock`.
///
/// `<key>` is [`harness_docker_containers::workspace_key`], not the workspace id: an `AF_UNIX` path is
/// capped at [`SOCKET_PATH_MAX`], and a 36-character uuid under an operator's database directory
/// overflows it — the socket cannot be bound at all. The directory is the same one the workspace's
/// container bundles live in, so a workspace's whole runtime sits under one name.
///
/// The socket belongs to the **workspace**, not to a session, and it is inside the runtime directory —
/// which is wiped at start-up and at shutdown, so a socket file can never outlive the harness that
/// served it.
pub fn socket_path(runtime_root: &Path, workspace: &str) -> PathBuf {
    runtime_root.join(harness_docker_containers::workspace_key(workspace)).join("docker.sock")
}

/// The longest a unix socket path may be on this platform.
///
/// `SUN_LEN` checks 108 bytes of `sun_path` **including** the terminating NUL, so 107 bytes of path is
/// the limit; `bind` refuses anything longer with `path must be shorter than SUN_LEN`. Kept here so the
/// refusal can say the number rather than repeat the kernel's sentence.
pub const SOCKET_PATH_MAX: usize = 107;

/// Serve a workspace's socket, removing a stale file first.
///
/// A socket file left by a killed harness is not an error to be reported to a client: it is ours, from a
/// run that is gone (its listeners died with it), and the whole runtime directory is swept at start-up.
/// Binding over it is therefore the right thing, but only after the path is known to be a socket.
pub async fn serve_workspace_socket(path: &Path, router: Router) -> Result<(), String> {
    // The path length is checked **before** anything is created: a database directory deep enough to
    // overflow `SUN_LEN` cannot be fixed by trying harder, and the operator needs the sentence that says
    // what to do about it rather than the kernel's own.
    let length = path.as_os_str().as_encoded_bytes().len();
    if length > SOCKET_PATH_MAX {
        return Err(format!(
            "the workspace socket path is {length} bytes and a unix socket path may be at most \
             {SOCKET_PATH_MAX}: '{}'. A short database directory (--database-dir) is what makes room \
             for it; the container runtime directory follows it",
            path.display()
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
        // The socket's directory is not world-readable: a container socket is a door into the container
        // runtime, and only the harness's own user has any business holding it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if path.symlink_metadata().is_ok() {
        std::fs::remove_file(path).map_err(|err| format!("cannot replace the stale socket '{}': {err}", path.display()))?;
    }
    let listener = tokio::net::UnixListener::bind(path)
        .map_err(|err| format!("cannot bind the workspace socket '{}': {err}", path.display()))?;
    harness_log::info("harness-docker-admin", format!("container socket at {}", path.display()));
    axum::serve(listener, router)
        .await
        .map_err(|err| format!("the workspace socket ended: {err}"))
}

/// Serve the admin port over TLS.
///
/// The `ServerConfig` is built by the deployment (`harness-tls`) with a client-certificate verifier, so
/// a connection that cannot present a certificate signed by the harness's own CA never reaches the
/// router at all — the authorization is the certificate, and nothing has to be stored to check it.
pub async fn serve_admin(listener: tokio::net::TcpListener, tls: Arc<rustls::ServerConfig>, router: Router) -> Result<(), String> {
    let address = listener.local_addr().map_err(|err| format!("the admin listener has no address: {err}"))?;
    harness_log::info(
        "harness-docker-admin",
        format!("docker admin API on https://{address} (client certificate required)"),
    );
    let acceptor = TlsAcceptor::from(tls);
    loop {
        // The listener's lifetime is this task's: when it is dropped the accept fails and the loop ends,
        // which is how the harness's own HTTPS server shuts down too.
        let (stream, _peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                harness_log::debug("harness-docker-admin", format!("the admin listener closed: {err}"));
                return Ok(());
            }
        };
        let acceptor = acceptor.clone();
        let router = router.clone();
        tokio::spawn(async move {
            // A connection that never completes a handshake — no certificate, or one we do not trust — is
            // dropped here, before any request is parsed.
            let Ok(stream) = acceptor.accept(stream).await else {
                harness_log::debug("harness-docker-admin", "a connection did not complete its TLS handshake");
                return;
            };
            let io = hyper_util::rt::TokioIo::new(stream);
            let service = hyper_util::service::TowerToHyperService::new(router);
            if let Err(err) = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection_with_upgrades(io, service)
                .await
            {
                harness_log::debug("harness-docker-admin", format!("a connection ended: {err}"));
            }
        });
    }
}
