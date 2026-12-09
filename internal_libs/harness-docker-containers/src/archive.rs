//! The Docker container archive door's safe, bounded tar operations (`specs/feature-sandboxed-containers.md` §6.2).
//!
//! The helper calls these **inside the container's root** (after a chroot or an overlay mount), so a
//! symlink in an archive can never name the host's filesystem. The tar library's `unpack_in` is the other
//! half of that rule: an entry called `../../outside` is refused rather than unpacked somewhere else.

use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// The largest archive a single `docker cp` holds in memory.
///
/// `cp` moves files, not images; 64 MiB is a useful ceiling for one request and prevents a client from
/// asking the admin port to buffer an unbounded tar. A larger copy is a sentence naming the ceiling, never
/// a full disk or an OOM.
pub const ARCHIVE_CAP: usize = 64 * 1024 * 1024;

/// Docker's `HEAD /containers/{id}/archive` answer, base64-encoded by the API in
/// `X-Docker-Container-Path-Stat`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathStat {
    pub name: String,
    pub size: u64,
    pub mode: u32,
    pub mtime: String,
    pub link_target: String,
}

/// A writer which refuses the first byte past a ceiling, so the tar is never first built unbounded and
/// only checked afterwards.
struct Capped(Vec<u8>);

impl Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(bytes.len()) > ARCHIVE_CAP {
            return Err(std::io::Error::new(std::io::ErrorKind::FileTooLarge, "the archive is larger than the 64 MiB limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Pack `path` from `root` into a tar, naming the top-level entry by its basename, as the Docker archive
/// API does. The path is **inside the container**; it is not interpreted as a host path.
pub fn pack(root: &Path, path: &str) -> Result<Vec<u8>, String> {
    let relative = safe_relative(path)?;
    let source = root.join(&relative);
    let metadata = std::fs::symlink_metadata(&source)
        .map_err(|err| format!("cannot stat '{path}' inside the container: {err}"))?;
    let name = relative.file_name().unwrap_or_else(|| std::ffi::OsStr::new("."));
    let mut builder = tar::Builder::new(Capped(Vec::new()));
    append_tree(&mut builder, &source, Path::new(name), &metadata)?;
    let capped = builder
        .into_inner()
        .map_err(|err| archive_error("cannot finish the container archive", err))?;
    Ok(capped.0)
}

/// Unpack a tar into `destination` **inside the container**, refusing an archive over the limit and every
/// path the tar crate cannot prove stays inside the destination.
pub fn unpack(root: &Path, destination: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > ARCHIVE_CAP {
        return Err(format!("the container archive is {} bytes; this build's `docker cp` limit is {} MiB", bytes.len(), ARCHIVE_CAP / (1024 * 1024)));
    }
    let destination = root.join(safe_relative(destination)?);
    std::fs::create_dir_all(&destination)
        .map_err(|err| format!("cannot create the copy destination inside the container: {err}"))?;
    let mut archive = tar::Archive::new(std::io::Cursor::new(bytes));
    // The helper is root in a one-uid user namespace: root-in-image is the operator on the host. Do not
    // apply a tar's host uid/gid to the upper — Docker's default `cp` makes the files the container user.
    archive.set_preserve_ownerships(false);
    archive
        .unpack(destination)
        .map_err(|err| archive_error("cannot unpack the container archive (a path may climb outside the destination)", err))?;
    Ok(())
}

/// The stat Docker puts in `X-Docker-Container-Path-Stat` for a path inside the container.
pub fn stat(root: &Path, path: &str) -> Result<PathStat, String> {
    use std::os::unix::fs::MetadataExt as _;
    let relative = safe_relative(path)?;
    let source = root.join(&relative);
    let metadata = std::fs::symlink_metadata(&source)
        .map_err(|err| format!("cannot stat '{path}' inside the container: {err}"))?;
    let link_target = if metadata.file_type().is_symlink() {
        std::fs::read_link(&source)
            .map(|target| target.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let mtime = chrono::DateTime::from_timestamp(metadata.mtime(), metadata.mtime_nsec() as u32)
        .map(|time| time.to_rfc3339())
        .unwrap_or_default();
    Ok(PathStat {
        name: relative.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        size: metadata.len(),
        mode: metadata.mode(),
        mtime,
        link_target,
    })
}

/// A normalised relative path **inside the container**. Docker's API writes absolute ones (`/etc/motd`);
/// the leading slash names the container's root, not the host's.
fn safe_relative(path: &str) -> Result<PathBuf, String> {
    if path.as_bytes().contains(&0) {
        return Err("the container path contains a NUL".to_string());
    }
    let path = Path::new(path);
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => result.push(part),
            Component::ParentDir | Component::Prefix(_) => {
                return Err(format!("the container path '{}' climbs outside its root", path.display()))
            }
        }
    }
    Ok(result)
}

fn append_tree(
    builder: &mut tar::Builder<Capped>,
    source: &Path,
    archive_name: &Path,
    metadata: &std::fs::Metadata,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let kind = metadata.file_type();
    if kind.is_symlink() {
        let target = std::fs::read_link(source)
            .map_err(|err| format!("cannot read the container's symlink '{}': {err}", source.display()))?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(metadata.mode() & 0o7777);
        header.set_uid(metadata.uid() as u64);
        header.set_gid(metadata.gid() as u64);
        header.set_mtime(metadata.mtime().max(0) as u64);
        builder
            .append_link(&mut header, archive_name, target)
            .map_err(|err| archive_error("cannot add a symlink to the container archive", err))?;
        return Ok(());
    }
    if kind.is_dir() {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(metadata.mode() & 0o7777);
        header.set_uid(metadata.uid() as u64);
        header.set_gid(metadata.gid() as u64);
        header.set_mtime(metadata.mtime().max(0) as u64);
        builder
            .append_data(&mut header, archive_name, std::io::empty())
            .map_err(|err| archive_error("cannot add a directory to the container archive", err))?;
        let mut entries: Vec<PathBuf> = std::fs::read_dir(source)
            .map_err(|err| format!("cannot read the container directory '{}': {err}", source.display()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            let name = entry.file_name().unwrap_or_default();
            let metadata = std::fs::symlink_metadata(&entry)
                .map_err(|err| format!("cannot stat the container path '{}': {err}", entry.display()))?;
            append_tree(builder, &entry, &archive_name.join(name), &metadata)?;
        }
        return Ok(());
    }
    if kind.is_file() {
        let mut file = std::fs::File::open(source)
            .map_err(|err| format!("cannot read the container file '{}': {err}", source.display()))?;
        let mut header = tar::Header::new_gnu();
        header.set_size(metadata.len());
        header.set_mode(metadata.mode() & 0o7777);
        header.set_uid(metadata.uid() as u64);
        header.set_gid(metadata.gid() as u64);
        header.set_mtime(metadata.mtime().max(0) as u64);
        builder
            .append_data(&mut header, archive_name, &mut file)
            .map_err(|err| archive_error("cannot add a file to the container archive (the 64 MiB limit may have been reached)", err))?;
        return Ok(());
    }
    Err(format!("the container path '{}' is a special file this build cannot copy", source.display()))
}

fn archive_error(context: &str, err: std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::FileTooLarge {
        format!("the container archive is larger than the {} MiB `docker cp` limit", ARCHIVE_CAP / (1024 * 1024))
    } else {
        format!("{context}: {err}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_archive_round_trips_files_directories_and_symlinks() {
        let root = harness_docker_testkit::scratch("harness-docker-containers-", "archive-round-trip");
        std::fs::create_dir_all(root.join("source/sub")).expect("the source");
        std::fs::write(root.join("source/sub/hello.txt"), b"hello").expect("the file");
        std::os::unix::fs::symlink("sub/hello.txt", root.join("source/link")).expect("the link");

        let tar = pack(&root, "/source").expect("the tar");
        let destination = root.join("destination");
        unpack(&root, "/destination", &tar).expect("the unpack");
        assert_eq!(std::fs::read(destination.join("source/sub/hello.txt")).expect("the bytes"), b"hello");
        assert_eq!(std::fs::read_link(destination.join("source/link")).expect("the symlink"), PathBuf::from("sub/hello.txt"));
        let stat = stat(&root, "/source/sub/hello.txt").expect("the stat");
        assert_eq!(stat.name, "hello.txt");
        assert_eq!(stat.size, 5);
    }

    #[test]
    fn an_archive_refuses_a_path_that_climbs_out_of_the_container() {
        assert!(safe_relative("../../etc/shadow").expect_err("an escape").contains("climbs outside"));
        assert!(safe_relative("/../../etc/shadow").expect_err("an escape").contains("climbs outside"));
    }
}
