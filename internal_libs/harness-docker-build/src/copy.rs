//! The build context's `COPY`/`ADD` walk: copying a source tree into the image's `upper`, and
//! fingerprinting exactly what a copy would read — which is what makes a step's cache key
//! content-addressed.
//!
//! Child of the crate root; the remote `ADD <url>` download lives in `fetch` and the engine in `build`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use harness_docker_images::Digest;

use crate::dockerignore;

/// Copy a file or a directory's contents into the tree.
///
/// Symlinks are copied **as links** (Docker's rule) and never followed, which is what keeps a link in
/// the context from reaching outside it.
pub(crate) fn copy_tree(
    from: &Path,
    to: &Path,
    upper: &Path,
    ignore: &dockerignore::DockerIgnore,
    relative: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = fs::symlink_metadata(from).map_err(|err| format!("cannot read {}: {err}", from.display()))?;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        fs::create_dir_all(to).map_err(|err| format!("cannot create {}: {err}", to.display()))?;
        set_mode(to, metadata.mode())?;
        let mut entries: Vec<PathBuf> = fs::read_dir(from)
            .map_err(|err| format!("cannot read {}: {err}", from.display()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            let name = entry.file_name().unwrap_or_default();
            let inside = relative.join(&name);
            // What the `.dockerignore` excludes is not part of the context, so it is not part of a
            // directory the walk copied either.
            let is_dir = entry.is_dir();
            if ignore.ignored(&inside, is_dir) {
                continue;
            }
            copy_tree(&entry, &to.join(name), upper, ignore, &inside)?;
        }
        return Ok(());
    }
    // The destination has to stay inside the tree the build is making.
    if !to.starts_with(upper) {
        return Err(format!("'{}' would land outside the image's filesystem", to.display()));
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    let _ = fs::remove_file(to);
    if file_type.is_symlink() {
        let target = fs::read_link(from).map_err(|err| format!("cannot read the link {}: {err}", from.display()))?;
        std::os::unix::fs::symlink(&target, to)
            .map_err(|err| format!("cannot create the symlink {}: {err}", to.display()))?;
        return Ok(());
    }
    fs::copy(from, to).map_err(|err| format!("cannot copy {}: {err}", from.display()))?;
    set_mode(to, metadata.mode())
}

/// Add everything a path holds to a fingerprint: its relative name, its mode and its **contents**.
///
/// A directory is walked in sorted order (the same order `copy_tree` copies it in), so the fingerprint of
/// a tree is the fingerprint of what a `COPY` of it would carry — and nothing else.
pub(crate) fn fingerprint_entry(root: &Path, path: &Path, texts: &mut Vec<String>) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = fs::symlink_metadata(path)
        .map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
    let relative = path.strip_prefix(root).unwrap_or(path);
    let kind = metadata.file_type();
    if kind.is_dir() {
        texts.push(format!("dir:{}:{:o}", relative.display(), metadata.mode() & 0o7777));
        let mut entries: Vec<PathBuf> = fs::read_dir(path)
            .map_err(|err| format!("cannot read '{}': {err}", path.display()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            fingerprint_entry(root, &entry, texts)?;
        }
        return Ok(());
    }
    if kind.is_symlink() {
        let target = fs::read_link(path).map_err(|err| format!("cannot read the link {}: {err}", path.display()))?;
        texts.push(format!("symlink:{}:{}", relative.display(), target.display()));
        return Ok(());
    }
    if kind.is_file() {
        let contents = fs::read(path).map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
        texts.push(format!(
            "file:{}:{:o}:{}",
            relative.display(),
            metadata.mode() & 0o7777,
            Digest::of_bytes(&contents)
        ));
        return Ok(());
    }
    texts.push(format!("other:{}:{:o}", relative.display(), metadata.mode() & 0o7777));
    Ok(())
}

pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
        .map_err(|err| format!("cannot set the mode of {}: {err}", path.display()))
}

/// One path component against a pattern with `*` (any run) and `?` (one character) — Go's
/// `filepath.Match` for the subset Dockerfiles write in a `COPY --from` source.
pub(crate) fn glob_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    // A tiny backtracking matcher: `*` remembers where it started so it can absorb more of the name.
    let (mut p, mut n) = (0usize, 0usize);
    let (mut star, mut resume) = (None, 0usize);
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some(p);
                resume = n;
                p += 1;
            }
            Some('?') => {
                p += 1;
                n += 1;
            }
            Some(character) if *character == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some(star) => {
                    p = star + 1;
                    resume += 1;
                    n = resume;
                }
                None => return false,
            },
        }
    }
    while pattern.get(p) == Some(&'*') {
        p += 1;
    }
    p == pattern.len()
}

/// Join and normalise `.`/`..` without touching the filesystem.
pub(crate) fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}
