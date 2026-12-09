//! The **container lifecycle** (`specs/feature-sandboxed-containers.md` §4.3, §7, §9).
//!
//! This crate is the half that is not the store and not the API: the OCI runtime specification a
//! container runs under, the root filesystem built from an image's layers, and — in the modules that
//! follow — the namespaces, the overlay, the processes and the sweeps that make a container's life
//! exactly as long as the harness's.
//!
//! Two pieces are here already, and both are the kind that are worth building before anything needs
//! privileges:
//!
//! * [`spec`] — the request type the surfaces fill in, and the OCI document it produces. The document is
//!   a faithful runtime spec, so the runtime half stays swappable (§13.3); the request type is where
//!   requirement 9 and §7.3 are enforced *by construction* (there is no field for a host bind mount, a
//!   capability or a host namespace);
//! * [`rootfs`] — the image's layers applied in order into one flattened tree, which is the read-only
//!   lower layer every container of that image shares. Whiteouts are applied while unpacking (an
//!   unprivileged process cannot create the character device overlayfs would use), and two rules that
//!   are security rather than tidiness are enforced and tested: no entry may name a path outside the
//!   tree, and no entry may be written through a symlink an earlier entry created.

pub mod manager;
pub mod archive;
pub mod network;
pub mod rootfs;
pub mod runtime;
pub mod spec;
pub mod state;
pub mod upper;

pub use manager::{
    normalize_name, ContainerManager, ContainerStats, ProcessRow, Sweep, Volume, WorkspaceRef, DEFAULT_GRACE,
};
pub use network::{ContainerNetwork, PortMapping, Reservation, SharedNetwork};
pub use rootfs::{unpack_image, Unpacked};
pub use runtime::{ExecOutput, ExecProcess, ProcessRuntime, Runtime, Spawned, EXIT_RUNTIME_FAILURE};
pub use state::{
    Change, ChangeKind, ContainerEvent, ContainerRecord, Exit, Health, HealthCheck, HealthStatus, Status,
};
pub use spec::{build, effective_config, volume_root, ContainerSpec, CreateRequest, Plan, UserSpec, VolumeMount};

/// The directory name a workspace's container runtime is keyed by — **not** its id, and the reason is a
/// hard limit rather than taste.
///
/// The workspace's own Docker socket lives at `<db>/runtime/containers/<key>/docker.sock`
/// (`specs/feature-sandboxed-containers.md` §6.1), and an `AF_UNIX` path is capped at `SUN_LEN` (108
/// bytes on Linux, including the terminating NUL). A workspace id is a 36-character uuid and the
/// database directory is the operator's to choose, so a directory named by the raw id overflows that on
/// an ordinary deployment — the socket simply cannot be bound (`path must be shorter than SUN_LEN`),
/// which is exactly what a deep database directory produced the first time this ran for real.
///
/// `sha256(workspace)[..12]` is stable — so a `kill -9` is swept as the same workspace's next time —
/// short enough to leave room, and filesystem-safe. The bundle layout keeps its shape otherwise
/// (`<key>/<container>/`), and the workspace id is in the container's own record.
pub fn workspace_key(workspace: &str) -> String {
    let digest = harness_docker_images::Digest::of_bytes(workspace.as_bytes());
    digest.hex().chars().take(12).collect()
}
/// A fresh scratch directory for a test.
///
/// The name carries the tag, the process **and the thread**: `cargo test` runs tests in parallel and
/// two of them may well want a directory called `record`, and a helper that wipes the directory it
/// hands out would then delete a tree another test is in the middle of building (which is exactly what
/// happened once — as a flaky `No such file or directory` on a file that had just been created).
#[cfg(test)]
pub(crate) fn scratch(tag: &str) -> std::path::PathBuf {
    harness_docker_testkit::tidy("harness-docker-containers-");
    let thread = std::thread::current().id();
    let dir = std::env::temp_dir().join(format!(
        "harness-docker-containers-{tag}-{}-{thread:?}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_key_is_short_stable_and_its_own() {
        // The key is what makes the workspace's Docker socket bindable at all
        // (`specs/feature-sandboxed-containers.md` §6.1): an `AF_UNIX` path is capped at `SUN_LEN`, and a
        // 36-character uuid under an operator's database directory does not fit. What matters is that the
        // key is short, that it never changes (the sweeps key on it), and that two workspaces cannot
        // collide onto one directory.
        let id = "c92f2eae-582c-4b8f-96e8-62ad9650fedf";
        let key = workspace_key(id);
        assert_eq!(key.len(), 12, "{key}");
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()), "{key}");
        assert_eq!(workspace_key(id), key, "the same id always keys the same directory");
        assert_ne!(workspace_key(id), workspace_key("3b0f2f3d-0000-0000-0000-000000000000"), "no collisions");

        // Room to spare at a realistic depth: the socket path is `<db>/runtime/containers/<key>/docker.sock`
        // and the limit is 107 bytes on Linux.
        let path = std::path::Path::new("/home/operator/.local/share/harness-harness/db")
            .join("runtime/containers")
            .join(workspace_key(id))
            .join("docker.sock");
        assert!(
            path.as_os_str().as_encoded_bytes().len() < 107,
            "{} bytes: {}",
            path.as_os_str().as_encoded_bytes().len(),
            path.display()
        );
    }
}
