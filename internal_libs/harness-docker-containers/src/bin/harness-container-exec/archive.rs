//! The archive operations (`docker cp`): stopped containers and running ones.
//!
//! Child of the `harness-container-exec` binary; the invariants each `unsafe` call
//! depends on are documented beside it.

use super::*;

/// An archive operation performed inside the container's root by the helper, so an absolute symlink in
/// the image is still inside the container and never names the host.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub(crate) enum ArchiveOperation {
    Out { path: String },
    In { path: String },
    Stat { path: String },
    /// Internal build operation: archive the host-visible overlay upper while joined to its user namespace.
    UpperOut { owners: std::collections::BTreeMap<std::path::PathBuf, (u32, u32)> },
    /// Internal build cleanup: grant directory access to the host only after the image is committed.
    PrepareUpperRemoval,
}

/// A stopped bundle's one-shot mount: the same user and mount namespace, overlay, mounts and pivot as a
/// container start, but no network peer and no image process — the requested archive is the whole job.
#[cfg(target_os = "linux")]
pub(crate) fn archive_stopped(
    spec: &harness_docker_containers::ContainerSpec,
    operation: &ArchiveOperation,
    inside_userns: bool,
) -> Result<(), String> {
    match operation {
        ArchiveOperation::UpperOut { .. } => {
            Err("archiving a build upper needs a running container's user namespace".to_string())
        }
        ArchiveOperation::PrepareUpperRemoval => {
            if spec.plan.uid_range > 0 && !inside_userns {
                let uid = unsafe { libc::getuid() };
                let gid = unsafe { libc::getgid() };
                return supervise_the_mapped_child(spec, uid, gid, user_name().as_deref());
            }
            if spec.plan.uid_range == 0 && !inside_userns {
                unshare_user(unsafe { libc::getuid() }, unsafe { libc::getgid() }, user_name().as_deref())?;
            }
            harness_docker_containers::upper::make_bundle_removable(&spec.plan.bundle)
        }
        _ => set_up(spec.clone(), Some(operation), inside_userns),
    }
}

/// The archive operation in an already-running container's namespaces, so symlinks and volumes mean what
/// they mean from inside the container.
#[cfg(target_os = "linux")]
pub(crate) fn archive_running(
    spec: &harness_docker_containers::ContainerSpec,
    pid: u32,
    operation: &ArchiveOperation,
) -> Result<(), String> {
    join(spec, pid, false, &[], &[], Some(operation))
}

/// Run one archive operation from the container's **own root** (the helper is already pivoted/chrooted).
#[cfg(target_os = "linux")]
pub(crate) fn perform_archive(operation: &ArchiveOperation) -> Result<(), String> {
    use std::io::{Read as _, Write as _};
    match operation {
        ArchiveOperation::Out { path } => {
            let bytes = harness_docker_containers::archive::pack(std::path::Path::new("/"), path)?;
            // **Flush, and never rely on `_exit` to do it.** Rust's stdout is a `LineWriter`: a tar is not
            // newline-terminated, so without this its last block — or a small tar, all of it — sits in the
            // userspace buffer and `_exit`, which this process uses everywhere, discards it. Measured with
            // the real CLI: `docker cp` out of a running container failed on a path stat that never arrived.
            let mut out = std::io::stdout().lock();
            out.write_all(&bytes)
                .map_err(|err| format!("cannot write the container archive: {err}"))?;
            out.flush()
                .map_err(|err| format!("cannot flush the container archive: {err}"))
        }
        ArchiveOperation::In { path } => {
            let cap = harness_docker_containers::archive::ARCHIVE_CAP as u64;
            let mut bytes = Vec::new();
            std::io::stdin()
                .take(cap + 1)
                .read_to_end(&mut bytes)
                .map_err(|err| format!("cannot read the archive from the client: {err}"))?;
            if bytes.len() as u64 > cap {
                return Err(format!(
                    "the uploaded archive is larger than the {} MiB `docker cp` limit",
                    cap / (1024 * 1024)
                ));
            }
            harness_docker_containers::archive::unpack(std::path::Path::new("/"), path, &bytes)
        }
        ArchiveOperation::Stat { path } => {
            let stat = harness_docker_containers::archive::stat(std::path::Path::new("/"), path)?;
            let bytes = serde_json::to_vec(&stat)
                .map_err(|err| format!("cannot write the container path stat: {err}"))?;
            let mut out = std::io::stdout().lock();
            out.write_all(&bytes)
                .map_err(|err| format!("cannot write the container path stat: {err}"))?;
            out.flush()
                .map_err(|err| format!("cannot flush the container path stat: {err}"))
        }
        ArchiveOperation::UpperOut { .. } | ArchiveOperation::PrepareUpperRemoval => {
            Err("this build operation requires a running container's user namespace".to_string())
        }
    }
}

/// Archive the raw upper while joined to the user namespace, so a uid from `/etc/subuid` can be read.
#[cfg(target_os = "linux")]
pub(crate) fn perform_upper_archive(
    spec: &harness_docker_containers::ContainerSpec,
    owners: &std::collections::BTreeMap<std::path::PathBuf, (u32, u32)>,
) -> Result<(), String> {
    use std::io::Write as _;
    let bundle = &spec.plan.bundle;
    let upper = bundle.join("upper");
    let scratch = bundle.join(format!(".upper-layer-{}.tar", std::process::id()));
    let result = (|| {
        let file = std::fs::File::create(&scratch)
            .map_err(|err| format!("cannot create the build-layer spool: {err}"))?;
        let (wrote, file) = harness_docker_containers::upper::archive_upper(&upper, owners, file)?;
        drop(file);
        if wrote {
            let mut source = std::fs::File::open(&scratch)
                .map_err(|err| format!("cannot read the build-layer spool: {err}"))?;
            let mut out = std::io::stdout().lock();
            std::io::copy(&mut source, &mut out)
                .map_err(|err| format!("cannot send the build layer to the harness: {err}"))?;
            out.flush()
                .map_err(|err| format!("cannot flush the build layer to the harness: {err}"))?;
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&scratch);
    result
}
