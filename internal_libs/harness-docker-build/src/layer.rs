//! The layer commit adapters: turning an overlay's `upper` directory into the tar layer a build (or a
//! `docker commit`) stores — whiteouts, opaque directories and the `--chown` headers included.
//!
//! Child of the crate root; the build engine lives in `build` and the configuration in `config`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use harness_docker_containers::{ContainerManager, WorkspaceRef};
use harness_docker_images::archive::OCI_LAYER_TAR;
use harness_docker_images::{ImageStore, Layer};

/// The tar of an overlay's upper directory: what the build changed, as a layer.
///
/// Three things make it a *diff* rather than a copy: a **whiteout** (the upper's character device 0/0)
/// becomes the `.wh.<name>` entry the unpacker reads as a deletion, an **opaque directory** (the
/// `user.overlay.opaque` this deployment's overlay is mounted with) becomes `.wh..wh..opq` inside it,
/// and everything else is written as it is. `None` when nothing changed at all.
pub(crate) fn commit_layer(
    store: &ImageStore,
    upper: &Path,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
) -> Result<Option<Layer>, String> {
    if !upper.is_dir() {
        return Ok(None);
    }
    let scratch = store.incoming_dir().join(format!("build-{}.tar", uuid::Uuid::new_v4()));
    if let Some(parent) = scratch.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    let file = fs::File::create(&scratch).map_err(|err| format!("cannot write {}: {err}", scratch.display()))?;
    let mut builder = tar::Builder::new(file);
    let mut wrote = false;
    let outcome = walk_into(upper, Path::new(""), &mut builder, &mut wrote, owners);
    if let Err(err) = outcome {
        let _ = fs::remove_file(&scratch);
        return Err(err);
    }
    builder.finish().map_err(|err| format!("cannot finish the layer: {err}"))?;
    drop(builder);

    if !wrote {
        let _ = fs::remove_file(&scratch);
        return Ok(None);
    }
    let size = fs::metadata(&scratch).map_err(|err| format!("cannot read {}: {err}", scratch.display()))?.len();
    let mut source = fs::File::open(&scratch).map_err(|err| format!("cannot read {}: {err}", scratch.display()))?;
    let digest = store.put_blob_from_reader(&mut source)?;
    let _ = fs::remove_file(&scratch);
    Ok(Some(Layer { digest, size, media_type: OCI_LAYER_TAR.to_string() }))
}

/// Commit a running build's upper. With a uid range, the namespace helper streams it to the host: mapped
/// non-root files can be mode 0700, so the host-side walk is not entitled to read them.
pub(crate) fn commit_running_layer(
    store: &ImageStore,
    manager: &ContainerManager,
    workspace: &WorkspaceRef,
    container: &str,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
) -> Result<Option<Layer>, String> {
    if manager.uid_range() == 0 {
        let record = manager.get(workspace, container)?;
        return commit_layer(store, &record.bundle.join("upper"), owners);
    }

    let scratch = store.incoming_dir().join(format!("build-{}.tar", uuid::Uuid::new_v4()));
    if let Some(parent) = scratch.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    let mut file = fs::File::create(&scratch).map_err(|err| format!("cannot write {}: {err}", scratch.display()))?;
    let archived = manager.archive_upper(workspace, container, owners, &mut file);
    drop(file);
    let wrote = match archived {
        Ok(wrote) => wrote,
        Err(err) => {
            let _ = fs::remove_file(&scratch);
            return Err(err);
        }
    };
    if !wrote {
        let _ = fs::remove_file(&scratch);
        return Ok(None);
    }
    let size = fs::metadata(&scratch).map_err(|err| format!("cannot read {}: {err}", scratch.display()))?.len();
    let mut source = fs::File::open(&scratch).map_err(|err| format!("cannot read {}: {err}", scratch.display()))?;
    let digest = store.put_blob_from_reader(&mut source)?;
    let _ = fs::remove_file(&scratch);
    Ok(Some(Layer { digest, size, media_type: OCI_LAYER_TAR.to_string() }))
}

/// Walk one directory of the upper into the archive, sorted so two builds of the same context write the
/// same bytes.
pub(crate) fn walk_into(
    directory: &Path,
    prefix: &Path,
    builder: &mut tar::Builder<fs::File>,
    wrote: &mut bool,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)
        .map_err(|err| format!("cannot read {}: {err}", directory.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let relative = prefix.join(&name);
        // The **deployment's** own files, not the image's: the runtime mounts `resolv.conf`,
        // `hostname` and `hosts` over the image's — and mounting over a file that lives in a lower layer
        // makes overlayfs copy it up, so they turn up in the upper without the build having changed
        // anything. Committing them would freeze a deployment's resolver into an image; they are
        // provided again at run time.
        if is_runtime_file(&relative) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        let kind = metadata.file_type();
        if kind.is_dir() {
            append_entry(builder, &relative, &metadata, None, owners)?;
            *wrote = true;
            // An opaque directory hides everything the lower layers had in it: the marker is what makes
            // `RUN rm -rf /etc/thing` mean something.
            if is_opaque(&path) {
                append_bytes_entry(builder, &relative.join(".wh..wh..opq"), b"")?;
            }
            walk_into(&path, &relative, builder, wrote, owners)?;
        } else if is_whiteout(&metadata) {
            // A deleted file: the marker the unpacker applies as a removal.
            let marker = relative.parent().unwrap_or(Path::new("")).join(format!(".wh.{name}"));
            append_bytes_entry(builder, &marker, b"")?;
            *wrote = true;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path).map_err(|err| format!("cannot read the link {}: {err}", path.display()))?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_mtime(0);
            builder
                .append_link(&mut header, &relative, &target)
                .map_err(|err| format!("cannot write the symlink {}: {err}", relative.display()))?;
            *wrote = true;
        } else if kind.is_file() {
            let mut source =
                fs::File::open(&path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            append_entry(builder, &relative, &metadata, Some(&mut source), owners)?;
            *wrote = true;
        }
        // A fifo, a socket or a device that is not a whiteout is skipped: the same rule the unpacker
        // applies (an unprivileged process cannot make a device node, and a container does not need one).
    }
    Ok(())
}

pub(crate) fn append_entry(
    builder: &mut tar::Builder<fs::File>,
    relative: &Path,
    metadata: &fs::Metadata,
    mut contents: Option<&mut fs::File>,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let mut header = tar::Header::new_gnu();
    header.set_size(if contents.is_some() { metadata.len() } else { 0 });
    header.set_mode(metadata.mode() & 0o7777);
    header.set_mtime(0);
    header.set_entry_type(if contents.is_some() { tar::EntryType::Regular } else { tar::EntryType::Directory });
    // `--chown` is the one thing about a file's metadata an unprivileged build cannot put on the host's
    // copy, so it is carried here and written into the layer's own header: the unpacker applies it
    // inside the image, where the ownership is a number in a tar and not a permission on this host.
    if let Some((uid, gid)) = owners.get(relative) {
        header.set_uid(*uid as u64);
        header.set_gid(*gid as u64);
    }
    header.set_cksum();
    // `append_data` is the call that copes with a **long name**: a path over 100 bytes does not fit the
    // ustar field, and `Header::set_path` refuses it — which is how apt's own cache files
    // (`…/security.ubuntu.com_ubuntu_dists_jammy-security_multiverse_binary-amd64_Packages.lz4`) failed a
    // build. `append_data` writes the GNU long-name entry that tar and every unpacker read back.
    match contents.as_mut() {
        Some(file) => builder
            .append_data(&mut header, relative, &mut **file)
            .map_err(|err| format!("cannot write '{}' into the layer: {err}", relative.display())),
        None => builder
            .append_data(&mut header, relative, std::io::empty())
            .map_err(|err| format!("cannot write '{}' into the layer: {err}", relative.display())),
    }
}

pub(crate) fn append_bytes_entry(builder: &mut tar::Builder<fs::File>, relative: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append_data(&mut header, relative, bytes)
        .map_err(|err| format!("cannot write '{}' into the layer: {err}", relative.display()))
}

/// Whether the overlay marked this directory opaque (`user.overlay.opaque`, which is the attribute an
/// unprivileged overlay mount uses — measured: this deployment's overlay is mounted with `userxattr`).
pub(crate) fn is_opaque(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let mut name = path.as_os_str().as_bytes().to_vec();
    name.push(0);
    let key = b"user.overlay.opaque\0";
    let mut value = [0u8; 8];
    let read = unsafe {
        libc::getxattr(
            name.as_ptr() as *const libc::c_char,
            key.as_ptr() as *const libc::c_char,
            value.as_mut_ptr() as *mut libc::c_void,
            value.len(),
        )
    };
    read > 0 && &value[..read as usize] == b"y"
}

/// The files the runtime provides to every container, which are never part of what a build changed.
pub(crate) fn is_runtime_file(relative: &Path) -> bool {
    matches!(
        relative.to_str(),
        Some("etc/resolv.conf") | Some("etc/hostname") | Some("etc/hosts")
    )
}

/// A whiteout in the upper: overlayfs marks a deletion with a character device whose numbers are 0/0.
pub(crate) fn is_whiteout(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    metadata.file_type().is_char_device() && metadata.rdev() == 0
}
