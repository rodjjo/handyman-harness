//! The overlay diff: a container's **upper** against the image's own tree, with the runtime's own
//! paths skipped, which is what `docker diff` answers.
//!
//! A child of the manager: it reads the same private fields, so the split needs no accessors.

use super::*;

impl ContainerManager {
    /// Run one command **inside** a running container and answer what it printed (`docker exec`, the
    /// agent's `container_exec` tool).
    ///
    /// The container must be **running**: a stopped one has no namespaces to join, and the sentence says
    /// which state it is in rather than "not found". The command runs with the container's own environment
    /// and working directory, in its namespaces, against its filesystem — so what it writes is on the
    /// container's overlay (the same upper layer the container's own process writes to), and it is visible
    /// to that process and to the next `exec`. The container's own state is untouched: an `exec` is not a
    /// lifecycle event, and the log stays the container's own output rather than the command's.
    ///
    /// What a container changed, as `docker diff` reads it: the overlay's **upper** against the image's
    /// own tree.
    ///
    /// Three kinds, and each is a fact about the two directories: a path that exists in both was
    /// **modified**, one that exists only in the upper was **added**, and a whiteout (the `0/0`
    /// character device overlayfs leaves where a file was deleted) is a **deletion**. The runtime's own
    /// paths are skipped — `/etc/resolv.conf`, `hostname` and `hosts`, which the deployment mounts over
    /// the image's, and `/proc`, `/dev` (with its sub-mounts) and `/sys`, whose mount targets the helper
    /// creates when an image has no such directory. Overlayfs records a created directory in the
    /// **upper**, so a diff that did not skip them would report the harness's own work as the
    /// container's — which is exactly what a real `docker diff` never shows. For the same reason a
    /// directory that **does** exist in the image is reported only when something inside it really
    /// changed: it is materialised in the upper whenever any entry below it is copied up, so `/etc`
    /// would otherwise be "changed" in every container. An **opaque** directory (one whose lower contents
    /// were cleared and which was then recreated) *is* a change even when it is empty, and it is reported
    /// as modified; its individual entries are not enumerated, which is the one thing this answer does not
    /// spell out.
    pub fn changes(&self, workspace: &WorkspaceRef, id_or_name: &str) -> Result<Vec<Change>, String> {
        let record = self.get(workspace, id_or_name)?;
        let digest = harness_docker_images::Digest::parse(&record.image)
            .map_err(|err| format!("the container's image '{}' is not a digest: {err}", record.image))?;
        let image = self.store.get_image(&digest)?;
        let lower = self.image_tree_path(&image);
        let upper = record.bundle.join("upper");
        let mut changes = Vec::new();
        if upper.is_dir() {
            walk_changes(&upper, Path::new(""), &lower, &mut changes)?;
        }
        changes.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(changes)
    }
}

/// The status a listing filters on, as the Docker API spells it.
pub fn is_running(record: &ContainerRecord) -> bool {
    record.status.is_running()
}

/// The paths the **runtime** provides, which are never the container's changes.
///
/// The three files are bind-mounted over the image's; `/proc`, `/dev` (and the sub-mounts the document
/// names) and `/sys` are mount targets the helper creates when an image has no such directory. Both
/// kinds end up in the overlay's upper — a mount target is created through the merged view — so a walk
/// that reported them would be reporting the harness. Skipping the entry skips its contents too, which
/// is correct: a mount covers it at run time, so nothing below it is on the container's overlay.
pub(crate) fn is_runtime_path(absolute: &str) -> bool {
    matches!(
        absolute,
        "/etc/resolv.conf"
            | "/etc/hostname"
            | "/etc/hosts"
            | "/proc"
            | "/dev"
            | "/dev/pts"
            | "/dev/shm"
            | "/dev/mqueue"
            | "/sys"
    )
}

/// Whether overlayfs marked a directory in the upper **opaque** — the marker a recreated directory
/// carries so that everything the image had below it is hidden. Linux is where the marker exists; a
/// runtime outside it has the same whiteout shape and this answers `false`.
#[cfg(target_os = "linux")]
pub(crate) fn is_opaque_directory(path: &Path) -> bool {
    crate::upper::is_opaque(path)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_opaque_directory(_path: &Path) -> bool {
    false
}

/// Walk a container's upper directory, comparing each entry with the image's own tree.
pub(crate) fn walk_changes(upper: &Path, prefix: &Path, lower: &Path, changes: &mut Vec<Change>) -> Result<(), String> {
    use std::os::unix::fs::FileTypeExt as _;
    let mut entries: Vec<PathBuf> = std::fs::read_dir(upper)
        .map_err(|err| format!("cannot read {}: {err}", upper.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let relative = prefix.join(&name);
        let absolute = format!("/{}", relative.display());
        if is_runtime_path(&absolute) {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        let in_lower = lower.join(&relative).exists();
        if metadata.file_type().is_char_device() && std::os::unix::fs::MetadataExt::rdev(&metadata) == 0 {
            // A deletion: overlayfs leaves a whiteout where the lower layer had a file.
            changes.push(Change { path: absolute, kind: ChangeKind::Deleted });
            continue;
        }
        if metadata.is_dir() {
            // Children first: whether this directory is itself a change depends on what was found in it
            // (see the note on `changes`), and the caller sorts the list by path at the end anyway.
            let opaque = is_opaque_directory(&path);
            let before = changes.len();
            walk_changes(&path, &relative, lower, changes)?;
            let changed_inside = changes.len() > before;
            // A directory the image never had is `Added` whether or not it is empty (what a `mkdir` in a
            // `RUN` means); one that exists in the image is `Modified` when something below it changed or
            // when it is **opaque** (recreated, hiding what the image had there); otherwise overlayfs
            // merely materialised it to hold a copied-up child — or one of the runtime's own files — and
            // that is not the container's change.
            let kind = if !in_lower {
                Some(ChangeKind::Added)
            } else if opaque || changed_inside {
                Some(ChangeKind::Modified)
            } else {
                None
            };
            if let Some(kind) = kind {
                changes.push(Change { path: absolute, kind });
            }
            continue;
        }
        changes.push(Change {
            path: absolute,
            kind: if in_lower { ChangeKind::Modified } else { ChangeKind::Added },
        });
    }
    Ok(())
}
