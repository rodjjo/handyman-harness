//! The **Docker API** a real `docker` client drives (`specs/feature-sandboxed-containers.md` §6).
//!
//! Two surfaces, one router, **one policy**:
//!
//! * the **admin** surface — a TCP port of its own, TLS with a client certificate, the operator's: pull,
//!   push, build, and every container verb ([`serve::serve_admin`]);
//! * the **workspace** surface — a unix socket inside the sandbox, found through `DOCKER_HOST`, where a
//!   workspace may run and manage its own containers of allowed images and nothing else
//!   ([`serve::serve_workspace_socket`]).
//!
//! [`policy::decide`] is the rule both go through, so the two transports cannot drift apart, and
//! [`api::router`] is the Docker-shaped half a client actually reads. The shapes are deliberately the
//! CLI's own: errors are `{"message": "…"}` because the client prints `message` verbatim, and a refusal
//! is a sentence naming the field and what to do instead — never a bare 403.

pub mod api;
pub mod policy;
pub mod serve;

pub use api::{router, Admin, Workspaces};
pub use policy::{decide, Action, Decision, Surface, WorkspaceView};
pub use serve::{serve_admin, serve_workspace_socket, socket_path};
