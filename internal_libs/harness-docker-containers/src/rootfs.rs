//! The container's **root filesystem**, built from an image's layers.
//!
//! The layers are tar archives (usually gzipped) applied **in order** into one flattened tree, and that
//! tree is the read-only lower layer of every container of that image — the container's own writes go
//! to its overlay upper, so an image is unpacked once and shared by every container of it.
//!
//! Flattening is what makes whiteouts possible without privileges. A whiteout (`.wh.<name>`, or
//! `.wh..wh..opq` for a whole directory) means "hide what the layers below put here"; the *overlayfs*
//! way to express that is a character device, and an unprivileged process cannot create one on a
//! host filesystem (measured: the superblock belongs to the initial namespace). So the whiteout is
//! applied **while unpacking**, which is equivalent — the tree is the result of the layers in order —
//! and it needs no capability at all.
//!
//! Two rules are security, not tidiness, and both are tested:
//!
//! * an entry may not name a path outside the tree (an absolute path, or one with `..` in it);
//! * an entry may not be written **through** a symlink an earlier entry created (`evil -> /etc`, then
//!   `evil/passwd`), which is the classic archive escape and the reason every destination's ancestors
//!   are checked before a write.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use harness_docker_images::{ImageDocument, ImageStore, Layer};

/// The marker that says a tree was unpacked completely; a tree without it is a leftover.
pub const COMPLETE_MARKER: &str = ".complete";

/// Where an image tree's recorded ownership lives: **beside** the tree, not inside it.
///
/// The tree is the shared read-only lower layer of every container of the image, so anything written
/// into it is visible to the container (`/.complete`, the completeness marker, already is). Ownership
/// cannot be applied while unpacking either: the unpacker runs as the operator, and `chown` to another
/// uid needs `CAP_CHOWN` on the filesystem's own user namespace, which an unprivileged process does not
/// have. So the intended owners are recorded here and applied **inside the container's user namespace**
/// when it starts (`harness-container-exec`), where a `chown` is a copy-up into the container's own
/// upper layer and the shared tree stays exactly as it was.
pub fn owners_path(tree: &Path) -> PathBuf {
    let name = tree
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_string());
    tree.with_file_name(format!("{name}.owners"))
}

/// What unpacking an image produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unpacked {
    /// The tree (the overlay's lower layer).
    pub path: PathBuf,
    /// Regular files written.
    pub files: u64,
    /// Their total size.
    pub bytes: u64,
    /// Directories created.
    pub directories: u64,
    /// Symlinks and hardlinks created.
    pub links: u64,
    /// Whiteouts applied (file- and directory-wide).
    pub whiteouts: u64,
    /// Entries skipped because an unprivileged process cannot make them (device nodes, fifos, sockets).
    pub skipped: u64,
    /// Paths whose owner is not root, recorded beside the tree for the container's helper to apply
    /// inside its user namespace (`owners_path`). Zero for an image that is entirely root's.
    pub owners: u64,
    /// Whether the tree was already there and nothing was unpacked.
    pub reused: bool,
}

/// Unpack every layer of `image` into `target`, in order, flattening it first.
///
/// `target` is left alone when it already holds a complete tree (the marker file is the proof), and the
/// unpack happens in a sibling directory that is renamed into place at the end — so a killed unpack
/// leaves a `.partial-…` directory that the next call overwrites, never a half-populated tree a
/// container could be started from.
pub fn unpack_image(store: &ImageStore, image: &ImageDocument, target: &Path) -> Result<Unpacked, String> {
    if target.join(COMPLETE_MARKER).is_file() {
        return Ok(Unpacked { path: target.to_path_buf(), reused: true, ..Unpacked::default() });
    }
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_string());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let staging = target.with_file_name(format!(".{name}.partial-{}-{stamp}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|err| format!("cannot create '{}': {err}", staging.display()))?;

    let mut unpacked = Unpacked { path: target.to_path_buf(), ..Unpacked::default() };
    let mut modes: Vec<(PathBuf, u32)> = Vec::new();
    let mut times: Vec<(PathBuf, i64)> = Vec::new();
    // Every path whose owner is not root, in the order the layers set it: what the container's helper
    // applies inside its user namespace when this tree becomes a container (`owners_path`).
    let mut owners: BTreeMap<PathBuf, (u32, u32)> = BTreeMap::new();
    let outcome = (|| -> Result<(), String> {
        for layer in &image.layers {
            unpack_layer(store, layer, &staging, &mut unpacked, &mut modes, &mut times, &mut owners)?;
        }
        apply_modes(&modes)?;
        std::fs::write(staging.join(COMPLETE_MARKER), format!("{}\n", image.id))
            .map_err(|err| format!("cannot mark the tree complete: {err}"))?;
        Ok(())
    })();
    if let Err(err) = outcome {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(err);
    }
    if target.exists() {
        // Another unpack finished first (two containers created at once): theirs is as good as ours.
        let _ = std::fs::remove_dir_all(&staging);
        return Ok(Unpacked { path: target.to_path_buf(), reused: true, ..Unpacked::default() });
    }
    std::fs::create_dir_all(target.parent().unwrap_or(Path::new("."))).ok();
    std::fs::rename(&staging, target).map_err(|err| {
        let _ = std::fs::remove_dir_all(&staging);
        format!("cannot adopt the unpacked image at '{}': {err}", target.display())
    })?;
    // The owners beside the tree, written after it is in place: a tree without the file simply has no
    // recorded ownership (every path is root's, which is what an unprivileged image is), and the
    // helper treats a missing file that way rather than failing a container over it.
    let owners_file = owners_path(target);
    if owners.is_empty() {
        let _ = std::fs::remove_file(&owners_file);
    } else {
        let mut text = String::new();
        for (path, (uid, gid)) in &owners {
            text.push_str(&format!("{uid} {gid} {}\n", path.display()));
        }
        if let Err(err) = std::fs::write(&owners_file, text) {
            harness_log::warn(
                "harness-docker-containers",
                format!("cannot record the image's owners in '{}': {err}", owners_file.display()),
            );
        }
        unpacked.owners = owners.len() as u64;
    }
    harness_log::info(
        "harness-docker-containers",
        format!(
            "unpacked {} into {} ({} files, {} bytes from {} layers, {} non-root owners)",
            image.display_name(),
            target.display(),
            unpacked.files,
            unpacked.bytes,
            image.layers.len(),
            unpacked.owners
        ),
    );
    Ok(unpacked)
}

/// Apply one layer's entries to the tree being built.
/// Unpack **one** layer tar into a directory that already exists — the build cache's replay of a step it
/// has already done once, and the same code `unpack_image` uses layer by layer, so a whiteout removes what
/// it names here exactly as it does there.
pub fn unpack_layer_into(store: &ImageStore, layer: &Layer, root: &Path) -> Result<(), String> {
    let mut unpacked = Unpacked::default();
    let mut modes = Vec::new();
    let mut times = Vec::new();
    let mut owners = BTreeMap::new();
    unpack_layer(store, layer, root, &mut unpacked, &mut modes, &mut times, &mut owners)?;
    apply_modes(&modes)?;
    apply_times(&times)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn unpack_layer(
    store: &ImageStore,
    layer: &Layer,
    root: &Path,
    unpacked: &mut Unpacked,
    modes: &mut Vec<(PathBuf, u32)>,
    times: &mut Vec<(PathBuf, i64)>,
    owners: &mut BTreeMap<PathBuf, (u32, u32)>,
) -> Result<(), String> {
    let blob = store.open_blob(&layer.digest)?;
    let reader: Box<dyn Read> = if layer.media_type.contains("gzip") {
        Box::new(flate2::read::GzDecoder::new(blob))
    } else if layer.media_type.is_empty() || layer.media_type.ends_with("tar") {
        Box::new(blob)
    } else if layer.media_type.contains("zstd") {
        return Err(format!(
            "the layer {} is zstd-compressed ({}), which this build cannot unpack yet",
            layer.digest, layer.media_type
        ));
    } else {
        return Err(format!("the layer {} has a media type this build does not know: {}", layer.digest, layer.media_type));
    };
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|err| format!("the layer {} is not a tar archive: {err}", layer.digest))?;
    for entry in entries {
        let mut entry = entry.map_err(|err| format!("the layer {} is damaged: {err}", layer.digest))?;
        let raw = entry.path().map_err(|err| format!("the layer {} has an unreadable entry: {err}", layer.digest))?.into_owned();
        // A `./` entry names the tree's own root, which is there: Docker's own layers start with one, so
        // it is counted as skipped and never treated as a path.
        let relative = match safe_path(&raw) {
            Ok(Some(relative)) => relative,
            Ok(None) => {
                unpacked.skipped += 1;
                continue;
            }
            Err(err) => return Err(format!("the layer {} {err}", layer.digest)),
        };
        // A whiteout is a marker, not a file: apply it and move on.
        if let Some(name) = whiteout_name(&relative) {
            apply_whiteout(root, &relative, name, unpacked)?;
            continue;
        }
        let destination = root.join(&relative);
        no_symlink_ancestors(root, &relative)?;
        let kind = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);
        // The entry's intended owner, remembered for the container's helper: an unprivileged unpack
        // cannot put it on the host's file, and a **later** layer that replaces the path with a
        // root-owned one takes the record away again — so the map is what the finished tree means, not
        // a history of it.
        let materialised = matches!(
            kind,
            tar::EntryType::Directory
                | tar::EntryType::Symlink
                | tar::EntryType::Link
                | tar::EntryType::Regular
                | tar::EntryType::Continuous
                | tar::EntryType::GNUSparse
        );
        if materialised {
            let uid = entry.header().uid().unwrap_or(0) as u32;
            let gid = entry.header().gid().unwrap_or(0) as u32;
            if uid == 0 && gid == 0 {
                owners.remove(&relative);
            } else {
                owners.insert(relative.clone(), (uid, gid));
            }
        }
        // The entry's own time, kept so that what is unpacked carries the time the layer recorded:
        // a **cached** build step replays a tar, and an image rebuilt from the replay has to be the same
        // image — with the clock's own reading of "now" in every header, it never would be.
        if let Ok(mtime) = entry.header().mtime() {
            times.push((destination.clone(), mtime as i64 * 1_000_000_000));
        }
        match kind {
            tar::EntryType::Directory => {
                std::fs::create_dir_all(&destination)
                    .map_err(|err| format!("cannot create '{}': {err}", destination.display()))?;
                modes.push((destination, mode & 0o7777));
                unpacked.directories += 1;
            }
            tar::EntryType::Symlink => {
                let target = entry
                    .link_name()
                    .map_err(|err| format!("the layer {} has an unreadable symlink: {err}", layer.digest))?
                    .ok_or_else(|| format!("the layer {} has a symlink with no target", layer.digest))?
                    .into_owned();
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
                }
                let _ = std::fs::remove_file(&destination);
                std::os::unix::fs::symlink(&target, &destination)
                    .map_err(|err| format!("cannot create the symlink '{}': {err}", destination.display()))?;
                unpacked.links += 1;
            }
            tar::EntryType::Link => {
                let target = entry
                    .link_name()
                    .map_err(|err| format!("the layer {} has an unreadable hardlink: {err}", layer.digest))?
                    .ok_or_else(|| format!("the layer {} has a hardlink with no target", layer.digest))?
                    .into_owned();
                let target = safe_path(&target)?.ok_or_else(|| {
                    format!("the layer {} hardlinks '{}' to the tree's own root", layer.digest, relative.display())
                })?;
                let source = root.join(&target);
                if !source.is_file() {
                    return Err(format!(
                        "the layer {} hardlinks '{}' to '{}', which is not in the tree",
                        layer.digest,
                        relative.display(),
                        target.display()
                    ));
                }
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
                }
                let _ = std::fs::remove_file(&destination);
                std::fs::hard_link(&source, &destination)
                    .map_err(|err| format!("cannot hardlink '{}': {err}", destination.display()))?;
                unpacked.links += 1;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse => {
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
                }
                let mut file = std::fs::File::create(&destination)
                    .map_err(|err| format!("cannot create '{}': {err}", destination.display()))?;
                let written = std::io::copy(&mut entry, &mut file)
                    .map_err(|err| format!("cannot write '{}': {err}", destination.display()))?;
                // The write bit stays on until every layer has been applied (a later layer overwrites
                // this file), which is why the entry's own mode is recorded and applied at the end.
                modes.push((destination, mode & 0o7777));
                unpacked.files += 1;
                unpacked.bytes += written;
            }
            // An unprivileged process cannot make a device node on a host filesystem, and a fifo or a
            // socket in an image is not something a container needs to start: they are counted and
            // skipped, and the count is in the report rather than hidden.
            tar::EntryType::Char | tar::EntryType::Block | tar::EntryType::Fifo => {
                unpacked.skipped += 1;
            }
            _ => {
                unpacked.skipped += 1;
            }
        }
    }
    Ok(())
}

/// The entry name that would escape the tree, or the relative path it is.
/// The relative path an entry names, or `None` when it names the tree's **own root** (`./`, `.`).
///
/// The root is not an escape and not nothing: Docker's own layers begin with a `./` entry (measured —
/// it is what refused a `docker load`ed busybox), and a directory entry for the directory that is
/// already there is simply nothing to do. Everything else about the name is checked here: `..` climbs
/// out, an absolute path points somewhere else, and either is refused with the sentence the caller
/// wraps in the layer's digest.
fn safe_path(raw: &Path) -> Result<Option<PathBuf>, String> {
    let mut relative = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(name) => relative.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("names '{}', which climbs out of the tree", raw.display()));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("names the absolute path '{}'", raw.display()));
            }
        }
    }
    Ok(if relative.as_os_str().is_empty() { None } else { Some(relative) })
}

/// The whiteout a relative path expresses, if it is one: `None` means it is an ordinary entry.
fn whiteout_name(relative: &Path) -> Option<&str> {
    relative.file_name().and_then(|name| name.to_str()).filter(|name| name.starts_with(".wh."))
}

/// Apply a whiteout: remove what the layers below put at that name, or (`.wh..wh..opq`) everything in
/// that directory.
fn apply_whiteout(root: &Path, relative: &Path, name: &str, unpacked: &mut Unpacked) -> Result<(), String> {
    let parent = relative.parent().unwrap_or(Path::new(""));
    if name == ".wh..wh..opq" {
        // The opaque marker means "ignore every entry the lower layers put *in this directory*".
        let directory = root.join(parent);
        if directory.is_dir() {
            for entry in std::fs::read_dir(&directory).map_err(|err| format!("cannot read '{}': {err}", directory.display()))? {
                let path = entry.map_err(|err| format!("cannot read '{}': {err}", directory.display()))?.path();
                remove_path(&path)?;
            }
        }
        unpacked.whiteouts += 1;
        return Ok(());
    }
    let hidden = root.join(parent).join(name.trim_start_matches(".wh."));
    remove_path(&hidden)?;
    unpacked.whiteouts += 1;
    Ok(())
}

/// Remove a file or a whole subtree, tolerating "it is not there" (a whiteout for something no layer
/// ever created is legal and common).
fn remove_path(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            std::fs::remove_dir_all(path).map_err(|err| format!("cannot remove '{}': {err}", path.display()))
        }
        Ok(_) => std::fs::remove_file(path).map_err(|err| format!("cannot remove '{}': {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot look at '{}': {err}", path.display())),
    }
}

/// Refuse a destination whose ancestors include a symlink an earlier entry created.
///
/// Without this, a layer containing `evil -> /etc` followed by `evil/passwd` would write outside the
/// tree: the destination path is built by joining, and the filesystem follows the symlink.
fn no_symlink_ancestors(root: &Path, relative: &Path) -> Result<(), String> {
    let mut walked = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (index, component) in components.iter().enumerate() {
        if index == components.len() - 1 {
            break;
        }
        if let Component::Normal(name) = component {
            walked.push(name);
            match std::fs::symlink_metadata(&walked) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(format!(
                        "writes through '{}', which is a symlink an earlier entry created",
                        walked.display()
                    ));
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(format!("cannot look at '{}': {err}", walked.display())),
            }
        }
    }
    Ok(())
}

/// Set one entry's mode, tolerating an entry a later layer's whiteout removed: the mode of something
/// that is no longer there is not a failure, and refusing the whole unpack over it would be wrong.
fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    match std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot set the mode of '{}': {err}", path.display())),
    }
}

/// Apply the modes the entries declared, files first and deepest directories first.
///
/// Waiting until every layer has been applied is what lets a later layer overwrite an earlier one: a
/// file created read-only would refuse the overwrite, and a directory created read-only would refuse
/// the entries inside it.
/// Restore the times the layer recorded, **children before parents**: creating an entry inside a
/// directory changes the directory's own time, so the last word has to be the directory's.
fn apply_times(times: &[(PathBuf, i64)]) -> Result<(), String> {
    let mut ordered: Vec<&(PathBuf, i64)> = times.iter().collect();
    ordered.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, nanos) in ordered {
        set_mtime(path, *nanos)?;
    }
    Ok(())
}

/// Set a path's modification time (following the link, except for a symlink, whose own time is what a
/// layer records).
fn set_mtime(path: &Path, nanos: i64) -> Result<(), String> {
    let seconds = nanos.div_euclid(1_000_000_000);
    let remainder = nanos.rem_euclid(1_000_000_000) as libc::c_long;
    let times = [
        libc::timespec { tv_sec: seconds as libc::time_t, tv_nsec: remainder },
        libc::timespec { tv_sec: seconds as libc::time_t, tv_nsec: remainder },
    ];
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("the path '{}' has a NUL in it", path.display()))?;
    let flags = if std::fs::symlink_metadata(path).map(|metadata| metadata.file_type().is_symlink()).unwrap_or(false) {
        libc::AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    // SAFETY: `utimensat` with a NUL-terminated path this function owns and a two-element `timespec`
    // array, both alive for the call.
    if unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), flags) } < 0 {
        return Err(format!("cannot set the time of '{}': {}", path.display(), std::io::Error::last_os_error()));
    }
    Ok(())
}

fn apply_modes(modes: &[(PathBuf, u32)]) -> Result<(), String> {
    let mut directories: Vec<&(PathBuf, u32)> = modes.iter().filter(|(path, _)| path.is_dir()).collect();
    directories.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, mode) in modes.iter().filter(|(path, _)| !path.is_dir()) {
        set_mode(path, *mode)?;
    }
    for (path, mode) in directories {
        set_mode(path, *mode)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_docker_images::{Digest, ImageConfig, Platform};

    /// One entry to put in a synthetic layer.
    enum Entry {
        File(&'static str, &'static [u8], u32),
        Directory(&'static str),
        Symlink(&'static str, &'static str),
        Hardlink(&'static str, &'static str),
        /// A whiteout entry: `.wh.<name>` for a file, `.wh..wh..opq` inside a directory.
        Whiteout(&'static str),
        /// A raw entry name, bypassing the tar crate's own path checks — how an escape is crafted.
        Raw(&'static str, &'static [u8]),
        /// A character device, which an unprivileged unpack cannot create.
        Device(&'static str),
        /// A file with an explicit owner: what the owners file is *for* (`path`, bytes, mode, uid, gid).
        Owned(&'static str, &'static [u8], u32, u32, u32),
    }

    /// Build a tar archive (uncompressed) from entries.
    fn a_tar(entries: &[Entry]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for entry in entries {
            match entry {
                Entry::File(path, bytes, mode) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(bytes.len() as u64);
                    header.set_mode(*mode);
                    header.set_cksum();
                    builder.append_data(&mut header, path, *bytes).expect("a tar entry");
                }
                Entry::Directory(path) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_size(0);
                    header.set_mode(0o755);
                    header.set_cksum();
                    builder.append_data(&mut header, path, std::io::empty()).expect("a tar entry");
                }
                Entry::Symlink(path, target) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_size(0);
                    header.set_mode(0o777);
                    builder.append_link(&mut header, path, target).expect("a tar entry");
                }
                Entry::Hardlink(path, target) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Link);
                    header.set_size(0);
                    header.set_mode(0o644);
                    builder.append_link(&mut header, path, target).expect("a tar entry");
                }
                Entry::Whiteout(path) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(0);
                    header.set_mode(0o644);
                    header.set_cksum();
                    builder.append_data(&mut header, path, std::io::empty()).expect("a tar entry");
                }
                Entry::Raw(name, bytes) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(bytes.len() as u64);
                    header.set_mode(0o644);
                    // The name field is written directly: `set_path` refuses exactly the names a hostile
                    // archive would use, which is what this entry exists to reproduce.
                    let raw = header.as_old_mut();
                    raw.name[..name.len()].copy_from_slice(name.as_bytes());
                    header.set_cksum();
                    builder.append(&header, *bytes).expect("a tar entry");
                }
                Entry::Owned(path, bytes, mode, uid, gid) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(bytes.len() as u64);
                    header.set_mode(*mode);
                    header.set_uid(*uid as u64);
                    header.set_gid(*gid as u64);
                    header.set_cksum();
                    builder.append_data(&mut header, path, *bytes).expect("a tar entry");
                }
                Entry::Device(path) => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Char);
                    header.set_size(0);
                    header.set_mode(0o666);
                    header.set_device_major(1).expect("a major");
                    header.set_device_minor(3).expect("a minor");
                    header.set_cksum();
                    builder.append_data(&mut header, path, std::io::empty()).expect("a tar entry");
                }
            }
        }
        builder.into_inner().expect("the archive")
    }

    /// Store an archive as a layer and describe it the way a manifest would.
    fn a_layer(store: &ImageStore, bytes: &[u8], media_type: &str) -> Layer {
        let digest = store.put_blob_bytes(bytes).expect("a blob");
        Layer { digest, size: bytes.len() as u64, media_type: media_type.to_string() }
    }

    const GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
    const PLAIN: &str = "application/vnd.oci.image.layer.v1.tar";

    fn an_image(layers: Vec<Layer>) -> ImageDocument {
        ImageDocument::new(
            Digest::of_bytes(b"a manifest"),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            Digest::of_bytes(b"a config"),
            ImageConfig::default(),
            layers,
            "docker.io",
        )
    }

    #[test]
    fn a_layer_s_non_root_owners_are_recorded_beside_the_tree() {
        let root = crate::scratch("unpack-owners");
        let store = ImageStore::new(root.join("store"));
        let layer = a_layer(
            &store,
            &a_tar(&[
                Entry::Directory("etc"),
                // The two shapes that matter: a group the base image gives a file (`root:shadow`), and a
                // uid a `RUN`'s `chown` created.
                Entry::Owned("etc/shadow", b"secret", 0o640, 0, 42),
                Entry::Owned("home", b"", 0o755, 1000, 1000),
                // A **later** entry for the same path makes it root's again, and the record must go with
                // it: the file is written in order, so the map is the finished tree's meaning.
                Entry::File("home", b"", 0o755),
                Entry::File("etc/motd", b"hello", 0o644),
            ]),
            PLAIN,
        );
        let image = an_image(vec![layer]);
        let target = root.join("tree");

        let unpacked = unpack_image(&store, &image, &target).expect("the unpack");
        assert_eq!(unpacked.owners, 1, "one path is not root's");
        let owners = std::fs::read_to_string(owners_path(&target)).expect("the owners file");
        assert_eq!(owners, "0 42 etc/shadow\n", "only the non-root path, in the tree's own spelling");

        // The tree itself keeps the operator's own ownership: the file is applied by the container's
        // helper inside its user namespace, never here.
        let metadata = std::fs::symlink_metadata(target.join("etc/shadow")).expect("the file");
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(metadata.uid(), unsafe { libc::getuid() }, "the tree stays host-owned");

        // An image whose layer is entirely root's has no owners file at all.
        let plain = a_layer(&store, &a_tar(&[Entry::File("etc/motd", b"hi", 0o644)]), PLAIN);
        let target = root.join("plain-tree");
        unpack_image(&store, &an_image(vec![plain]), &target).expect("the second unpack");
        assert!(!owners_path(&target).exists(), "nothing to record, no file");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_layer_is_unpacked_into_a_tree_with_its_files_directories_and_modes() {
        let root = crate::scratch("unpack-basic");
        let store = ImageStore::new(root.join("store"));
        let layer = a_layer(
            &store,
            &a_tar(&[
                Entry::Directory("etc"),
                Entry::File("etc/motd", b"hello\n", 0o644),
                Entry::File("bin/run", b"#!/bin/sh\n", 0o755),
                Entry::Symlink("bin/sh", "/bin/run"),
            ]),
            PLAIN,
        );
        let image = an_image(vec![layer]);
        let target = root.join("tree");

        let unpacked = unpack_image(&store, &image, &target).expect("the unpack");
        assert!(!unpacked.reused);
        assert_eq!(unpacked.files, 2);
        assert_eq!(unpacked.links, 1);
        assert_eq!(unpacked.directories, 1);
        assert_eq!(std::fs::read(target.join("etc/motd")).expect("the file"), b"hello\n");
        assert_eq!(std::fs::read_link(target.join("bin/sh")).expect("the symlink"), PathBuf::from("/bin/run"));
        assert!(target.join(COMPLETE_MARKER).is_file());
        // The modes the archive declared are the modes on disk.
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(target.join("bin/run")).expect("the file").permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let mode = std::fs::metadata(target.join("etc/motd")).expect("the file").permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "a read-only file is read-only once the tree is finished");

        // Nothing partial is left behind, and a second call reuses the tree.
        assert_eq!(
            std::fs::read_dir(&root).expect("the scratch").filter_map(Result::ok).count(),
            2,
            "the store and the tree, and no staging directory"
        );
        let again = unpack_image(&store, &image, &target).expect("the second call");
        assert!(again.reused);
        assert_eq!(again.files, 0, "nothing was unpacked twice");
    }

    #[test]
    fn a_later_layer_overwrites_a_file_and_a_whiteout_removes_one() {
        let root = crate::scratch("unpack-layers");
        let store = ImageStore::new(root.join("store"));
        let first = a_layer(
            &store,
            &a_tar(&[Entry::File("app/config", b"one", 0o644), Entry::File("app/gone", b"bye", 0o644)]),
            PLAIN,
        );
        let second = a_layer(
            &store,
            &a_tar(&[
                Entry::File("app/config", b"two", 0o644),
                Entry::Whiteout("app/.wh.gone"),
            ]),
            PLAIN,
        );
        let image = an_image(vec![first, second]);
        let target = root.join("tree");

        let unpacked = unpack_image(&store, &image, &target).expect("the unpack");
        assert_eq!(std::fs::read(target.join("app/config")).expect("the file"), b"two");
        assert!(!target.join("app/gone").exists(), "the whiteout removed it");
        assert!(!target.join("app/.wh.gone").exists(), "and the marker itself is not a file");
        assert_eq!(unpacked.whiteouts, 1);
        assert_eq!(unpacked.files, 3, "both copies of config and gone, before the whiteout");
    }

    #[test]
    fn an_opaque_whiteout_clears_a_directory_the_lower_layers_filled() {
        let root = crate::scratch("unpack-opaque");
        let store = ImageStore::new(root.join("store"));
        let first = a_layer(
            &store,
            &a_tar(&[
                Entry::Directory("var/lib"),
                Entry::File("var/lib/old", b"old", 0o644),
                Entry::File("var/lib/keep", b"keep", 0o644),
            ]),
            PLAIN,
        );
        let second = a_layer(
            &store,
            &a_tar(&[Entry::Whiteout("var/lib/.wh..wh..opq"), Entry::File("var/lib/new", b"new", 0o644)]),
            PLAIN,
        );
        let image = an_image(vec![first, second]);
        let target = root.join("tree");

        unpack_image(&store, &image, &target).expect("the unpack");
        // Everything the lower layer put *in that directory* is gone; a file elsewhere is untouched.
        assert!(!target.join("var/lib/old").exists());
        assert!(!target.join("var/lib/keep").exists());
        assert_eq!(std::fs::read(target.join("var/lib/new")).expect("the new file"), b"new");
        assert!(target.join("var/lib").is_dir(), "the directory itself stays");
    }

    #[test]
    fn a_path_that_climbs_out_of_the_tree_is_refused() {
        let root = crate::scratch("unpack-escape");
        let store = ImageStore::new(root.join("store"));
        let climbing = a_layer(&store, &a_tar(&[Entry::Raw("../outside", b"owned")]), PLAIN);
        let absolute = a_layer(&store, &a_tar(&[Entry::Raw("/etc/owned", b"owned")]), PLAIN);
        let target = root.join("tree");

        let refused = unpack_image(&store, &an_image(vec![climbing]), &target).expect_err("it must be refused");
        assert!(refused.contains("climbs out of the tree"), "{refused}");
        assert!(!root.join("outside").exists());
        let refused = unpack_image(&store, &an_image(vec![absolute]), &target).expect_err("it must be refused");
        assert!(refused.contains("absolute path"), "{refused}");
        // Neither attempt left a half-built tree for a container to start from.
        assert!(!target.exists());
        assert_eq!(
            std::fs::read_dir(&root).expect("the scratch").filter_map(Result::ok).count(),
            1,
            "only the store is left"
        );
    }

    /// Docker's own layers begin with a `./` entry — the root of the image. Refusing it made a
    /// `docker load`ed busybox unrunnable (*"the layer … names './', which is no path at all"*), which
    /// is how this was found: the root is there, so the entry is nothing to do.
    #[test]
    fn a_layer_that_names_the_root_unpacks_like_any_other() {
        let root = crate::scratch("unpack-root-entry");
        let store = ImageStore::new(root.join("store"));
        let layer = a_layer(
            &store,
            &a_tar(&[
                Entry::Directory("./"),
                Entry::File("./etc/motd", b"root entry\n", 0o644),
                Entry::Directory("./bin"),
                Entry::File("./bin/sh", b"#!/bin/sh\n", 0o755),
            ]),
            PLAIN,
        );
        let target = root.join("tree");
        let unpacked = unpack_image(&store, &an_image(vec![layer]), &target).expect("the unpack");
        assert_eq!(unpacked.files, 2, "the two files are there");
        assert_eq!(unpacked.skipped, 1, "the root entry itself is counted, not written");
        assert_eq!(std::fs::read_to_string(target.join("etc/motd")).expect("the file"), "root entry\n");
        assert!(target.join("bin/sh").is_file());
    }

    #[test]
    fn a_write_through_a_symlinked_directory_is_refused() {
        let root = crate::scratch("unpack-symlink-escape");
        let store = ImageStore::new(root.join("store"));
        // The classic escape: a symlink pointing out of the tree, then a file written through it.
        let layer = a_layer(
            &store,
            &a_tar(&[Entry::Symlink("evil", "/etc"), Entry::File("evil/passwd", b"root::0:0", 0o644)]),
            PLAIN,
        );
        let target = root.join("tree");
        let refused = unpack_image(&store, &an_image(vec![layer]), &target).expect_err("it must be refused");
        assert!(refused.contains("which is a symlink an earlier entry created"), "{refused}");
        assert!(!target.exists(), "the tree was not adopted");
    }

    #[test]
    fn a_hardlink_becomes_a_hardlink_and_one_to_nowhere_is_refused() {
        let root = crate::scratch("unpack-hardlink");
        let store = ImageStore::new(root.join("store"));
        let layer = a_layer(
            &store,
            &a_tar(&[Entry::File("bin/tool", b"a tool", 0o755), Entry::Hardlink("bin/other", "bin/tool")]),
            PLAIN,
        );
        let target = root.join("tree");
        unpack_image(&store, &an_image(vec![layer.clone()]), &target).expect("the unpack");
        assert_eq!(std::fs::read(target.join("bin/other")).expect("the link"), b"a tool");

        // A hardlink whose target is not in the tree is a layer we cannot apply faithfully.
        let root = crate::scratch("unpack-hardlink-missing");
        let store = ImageStore::new(root.join("store"));
        let broken = a_layer(&store, &a_tar(&[Entry::Hardlink("bin/other", "bin/nowhere")]), PLAIN);
        let refused = unpack_image(&store, &an_image(vec![broken]), &root.join("tree")).expect_err("it must be refused");
        assert!(refused.contains("is not in the tree"), "{refused}");
    }

    #[test]
    fn a_device_entry_is_skipped_rather_than_created_and_the_report_says_so() {
        let root = crate::scratch("unpack-device");
        let store = ImageStore::new(root.join("store"));
        let layer = a_layer(&store, &a_tar(&[Entry::File("f", b"x", 0o644), Entry::Device("dev/null")]), PLAIN);
        let target = root.join("tree");
        let unpacked = unpack_image(&store, &an_image(vec![layer]), &target).expect("the unpack");
        assert_eq!(unpacked.skipped, 1);
        assert!(!target.join("dev/null").exists(), "an unprivileged unpack cannot make a device node");
        assert!(target.join("f").is_file());
    }

    #[test]
    fn a_gzipped_layer_and_a_plain_one_unpack_the_same_way() {
        let root = crate::scratch("unpack-gzip");
        let store = ImageStore::new(root.join("store"));
        let tar = a_tar(&[Entry::File("hello", b"world", 0o644)]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &tar).expect("gzip");
        let gzipped = encoder.finish().expect("gzip");
        let layer = a_layer(&store, &gzipped, GZIP);
        let target = root.join("tree");
        unpack_image(&store, &an_image(vec![layer]), &target).expect("the unpack");
        assert_eq!(std::fs::read(target.join("hello")).expect("the file"), b"world");
    }

    #[test]
    fn a_media_type_this_build_cannot_unpack_is_refused_by_name() {
        let root = crate::scratch("unpack-zstd");
        let store = ImageStore::new(root.join("store"));
        let layer = a_layer(&store, b"not really zstd", "application/vnd.oci.image.layer.v1.tar+zstd");
        let refused = unpack_image(&store, &an_image(vec![layer]), &root.join("tree")).expect_err("it must be refused");
        assert!(refused.contains("zstd-compressed"), "{refused}");
        let unknown = a_layer(&store, b"whatever", "application/vnd.example.mystery");
        let refused = unpack_image(&store, &an_image(vec![unknown]), &root.join("tree2")).expect_err("it must be refused");
        assert!(refused.contains("media type this build does not know"), "{refused}");
    }

    #[test]
    fn a_damaged_layer_leaves_no_half_built_tree() {
        let root = crate::scratch("unpack-damaged");
        let store = ImageStore::new(root.join("store"));
        // A gzip stream that is cut in the middle: the unpack fails *after* it has written files.
        let tar = a_tar(&[Entry::File("a", b"aaaa", 0o644), Entry::File("b", b"bbbb", 0o644)]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &tar).expect("gzip");
        let mut gzipped = encoder.finish().expect("gzip");
        gzipped.truncate(gzipped.len() / 2);
        let layer = a_layer(&store, &gzipped, GZIP);
        let target = root.join("tree");
        let refused = unpack_image(&store, &an_image(vec![layer]), &target).expect_err("the layer is damaged");
        assert!(!refused.is_empty());
        assert!(!target.exists(), "no tree was adopted");
        assert_eq!(
            std::fs::read_dir(&root).expect("the scratch").filter_map(Result::ok).count(),
            1,
            "and no staging directory was left behind"
        );
    }
}
