//! Operations on an overlay's **upper** directory that need the container's user namespace.
//!
//! A mapped non-root uid owns its files as a host subuid. The harness process deliberately stays outside
//! that namespace, so walking the upper as the operator fails on an image's private directories (apt's
//! `/var/cache/apt/archives/partial`, mode 0700, is a real example). The runtime helper joins the user
//! namespace and calls these functions there; the same deterministic tar is then committed by the build.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Archive the overlay upper as one OCI layer, preserving whiteouts and opaque directories.
///
/// Returns whether the upper contained any layer entries. The writer still receives a valid empty tar
/// when it did not; callers can discard it using the boolean. The path is read from the caller's mount
/// namespace, so a build can invoke this after joining the container's user namespace without pivoting.
#[cfg(target_os = "linux")]
pub fn archive_upper<W: Write>(
    upper: &Path,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
    output: W,
) -> Result<(bool, W), String> {
    if !upper.is_dir() {
        return Ok((false, output));
    }
    let mut builder = tar::Builder::new(output);
    let mut wrote = false;
    walk_into(upper, Path::new(""), &mut builder, &mut wrote, owners)?;
    builder
        .finish()
        .map_err(|err| format!("cannot finish the layer: {err}"))?;
    let output = builder
        .into_inner()
        .map_err(|err| format!("cannot finish the layer: {err}"))?;
    Ok((wrote, output))
}

/// Add the permissions the host-side deleter needs on every directory of a finished container's tree —
/// the overlay's `upper` and the overlay's own `work` — while a mapped user namespace still exists.
///
/// **Every permission class**, and that is the lesson a real build taught. A directory an image's
/// non-root user creates can carry the operator's own **gid** on the host: the container's gid `0` is
/// mapped to the operator's gid, so apt's `_apt` directories arrive as `100099:1000`. The operator then
/// matches the file's *group* class, and POSIX applies the class that matches rather than falling
/// through to `other` — so opening only the `other` bits left those mode-0700 `partial` directories
/// unreadable and the whole bundle's removal failed with `EACCES`, which is exactly what the
/// `dockerfiles/guestfs.Dockerfile` acceptance build reproduced. The walk runs as namespace root, which
/// is what makes `chmod` on a subuid-owned inode possible at all.
///
/// Called only once a build has committed (or failed) or a container has stopped, so the tree is about
/// to be deleted; the bundle's own directory stays mode 0700, so widening inside it exposes nothing.
#[cfg(target_os = "linux")]
pub fn make_bundle_removable(bundle: &Path) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    fn visit(directory: &Path) -> Result<(), String> {
        let mut entries: Vec<PathBuf> = fs::read_dir(directory)
            .map_err(|err| {
                format!(
                    "cannot read {} in the container's user namespace: {err}",
                    directory.display()
                )
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for path in entries {
            let metadata = fs::symlink_metadata(&path).map_err(|err| {
                format!(
                    "cannot stat {} in the container's user namespace: {err}",
                    path.display()
                )
            })?;
            if metadata.is_dir() {
                let mode = metadata.mode() & 0o7777;
                fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o777)).map_err(
                    |err| {
                        format!(
                            "cannot make {} removable by the harness: {err}",
                            path.display()
                        )
                    },
                )?;
                visit(&path)?;
            }
        }
        Ok(())
    }

    for name in ["upper", "work"] {
        let directory = bundle.join(name);
        if directory.is_dir() {
            visit(&directory)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn walk_into<W: Write>(
    directory: &Path,
    prefix: &Path,
    builder: &mut tar::Builder<W>,
    wrote: &mut bool,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)
        .map_err(|err| {
            format!(
                "cannot read {} in the container's user namespace: {err}",
                directory.display()
            )
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let relative = prefix.join(&name);
        // These are supplied afresh by the runtime; copying their mounted-up versions into an image would
        // freeze a deployment's resolver and hostname.
        if is_runtime_file(&relative) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)
            .map_err(|err| format!("cannot stat {}: {err}", path.display()))?;
        let kind = metadata.file_type();
        if kind.is_dir() {
            append_entry(builder, &relative, &metadata, None, owners)?;
            *wrote = true;
            if is_opaque(&path) {
                append_bytes_entry(builder, &relative.join(".wh..wh..opq"), b"")?;
            }
            walk_into(&path, &relative, builder, wrote, owners)?;
        } else if is_whiteout(&metadata) {
            let marker = relative
                .parent()
                .unwrap_or(Path::new(""))
                .join(format!(".wh.{name}"));
            append_bytes_entry(builder, &marker, b"")?;
            *wrote = true;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|err| format!("cannot read link {}: {err}", path.display()))?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_mtime(0);
            builder
                .append_link(&mut header, &relative, &target)
                .map_err(|err| format!("cannot write symlink {}: {err}", relative.display()))?;
            *wrote = true;
        } else if kind.is_file() {
            let mut source = fs::File::open(&path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            append_entry(builder, &relative, &metadata, Some(&mut source), owners)?;
            *wrote = true;
        }
        // Fifo, socket and non-whiteout device entries are intentionally skipped.
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn append_entry<W: Write>(
    builder: &mut tar::Builder<W>,
    relative: &Path,
    metadata: &fs::Metadata,
    mut contents: Option<&mut fs::File>,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let mut header = tar::Header::new_gnu();
    header.set_size(contents.as_ref().map(|_| metadata.len()).unwrap_or(0));
    header.set_mode(metadata.mode() & 0o7777);
    header.set_mtime(0);
    header.set_entry_type(if contents.is_some() {
        tar::EntryType::Regular
    } else {
        tar::EntryType::Directory
    });
    // The file's **own** ownership, as this walker sees it: this code runs inside the container's user
    // namespace (`harness-container-exec --archive`), so `metadata.uid()` is the *container's* uid — the
    // one a `chown` in a `RUN` set — and writing it into the header is what makes that `chown` survive
    // into the image. `owners` still wins for a path whose ownership the build knows better than the
    // filesystem does (`COPY --chown`, whose target may not be writable on the host at all).
    let (uid, gid) = owners
        .get(relative)
        .copied()
        .unwrap_or_else(|| (metadata.uid(), metadata.gid()));
    header.set_uid(uid as u64);
    header.set_gid(gid as u64);
    header.set_cksum();
    match contents.as_mut() {
        Some(file) => builder
            .append_data(&mut header, relative, &mut **file)
            .map_err(|err| {
                format!(
                    "cannot write '{}' into the layer: {err}",
                    relative.display()
                )
            }),
        None => builder
            .append_data(&mut header, relative, io::empty())
            .map_err(|err| {
                format!(
                    "cannot write '{}' into the layer: {err}",
                    relative.display()
                )
            }),
    }
}

#[cfg(target_os = "linux")]
fn append_bytes_entry<W: Write>(
    builder: &mut tar::Builder<W>,
    relative: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append_data(&mut header, relative, bytes)
        .map_err(|err| {
            format!(
                "cannot write '{}' into the layer: {err}",
                relative.display()
            )
        })
}

#[cfg(target_os = "linux")]
pub(crate) fn is_opaque(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let mut name = path.as_os_str().as_bytes().to_vec();
    name.push(0);
    let key = b"user.overlay.opaque\0";
    let mut value = [0u8; 8];
    let read = unsafe {
        libc::getxattr(
            name.as_ptr().cast(),
            key.as_ptr().cast(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    read > 0 && &value[..read as usize] == b"y"
}

#[cfg(target_os = "linux")]
fn is_runtime_file(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some("etc/resolv.conf") | Some("etc/hostname") | Some("etc/hosts")
    )
}

#[cfg(target_os = "linux")]
fn is_whiteout(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    metadata.file_type().is_char_device() && metadata.rdev() == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn the_layer_archiver_keeps_files_and_the_cleanup_opens_every_permission_class() {
        let bundle = crate::scratch("upper-archive");
        let upper = bundle.join("upper");
        fs::create_dir_all(upper.join("nested")).expect("nested dir");
        fs::write(upper.join("nested/file"), b"data").expect("file");
        fs::set_permissions(upper.join("nested"), fs::Permissions::from_mode(0o700))
            .expect("private mode");
        // The overlay's own work directory is part of the same tree and is opened too.
        fs::create_dir_all(bundle.join("work/work")).expect("work dir");
        fs::set_permissions(bundle.join("work/work"), fs::Permissions::from_mode(0o700))
            .expect("work mode");

        let mut bytes = Vec::new();
        let (wrote, _) = archive_upper(&upper, &BTreeMap::new(), &mut bytes).expect("archive");
        assert!(wrote);
        let mut archive = tar::Archive::new(bytes.as_slice());
        let entries: Vec<_> = archive
            .entries()
            .expect("entries")
            .map(Result::unwrap)
            .collect();
        assert_eq!(entries.len(), 2);

        make_bundle_removable(&bundle).expect("make removable");
        for directory in [upper.join("nested"), bundle.join("work/work")] {
            let mode = fs::metadata(&directory)
                .expect("the directory")
                .permissions()
                .mode();
            // **All three classes**: the deleting identity may be the owner, may share the file's
            // group (a container gid 0 maps to the operator's gid), or may be neither — and POSIX
            // applies the class that matches instead of falling through to `other`.
            assert_eq!(mode & 0o777, 0o777, "{} opened to every class", directory.display());
        }
        fs::remove_dir_all(&bundle)
            .expect("host cleanup after the namespace owner granted directory access");
    }
}
