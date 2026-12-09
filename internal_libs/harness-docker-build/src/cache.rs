//! The build **cache** (`specs/feature-sandboxed-containers.md` §11.1).
//!
//! Docker's legacy builder re-runs nothing it has already run: every instruction has a key made of the
//! key before it and the instruction itself (plus, for a `COPY`/`ADD`, the bytes it carries), and a key
//! the daemon has seen means the step's result is reused instead of recomputed. This is that, with the
//! store as the cache:
//!
//! * **content-addressed**: a step's key is a SHA-256 over the parent key, the instruction's canonical
//!   text and whatever the step reads (the context bytes it copies, the image a `COPY --from` reads);
//! * **store-local and deployment-wide**: every build in this store shares it, so a second build of the
//!   same file costs nothing even in another workspace — which is what "the cache" means here;
//! * the **delta** each step produced is a blob in the store (a tar of what changed, whiteouts included),
//!   so a hit replays it into the stage's overlay instead of running the step;
//! * `--no-cache` neither reads nor writes it, and `build prune` deletes it and reclaims the blobs
//!   nothing else names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harness_docker_images::{Digest, ImageStore, Layer};

/// The build cache, rooted inside the image store (`<store>/cache/build`).
///
/// An entry is one small file: `<root>/steps/<key>` holds the digest of the delta blob, and
/// `<root>/stages/<key>` holds the digest of a whole stage's layer (what `--cache-from` seeds from, and
/// what a stage that hit every step already has).
#[derive(Debug, Clone)]
pub struct BuildCache {
    root: PathBuf,
}

impl BuildCache {
    /// The cache of a store.
    pub fn new(store_root: &Path) -> BuildCache {
        BuildCache { root: store_root.join("cache").join("build") }
    }

    /// The delta a step's key was recorded with, when it has been seen.
    pub fn step(&self, key: &str) -> Option<Digest> {
        read_digest(&self.root.join("steps").join(key))
    }

    /// Record the delta a step produced.
    pub fn record_step(&self, key: &str, delta: &Digest) -> Result<(), String> {
        write_digest(&self.root.join("steps").join(key), delta)
    }

    /// The layer a whole **stage's** chain of keys was recorded with.
    pub fn stage(&self, key: &str) -> Option<Digest> {
        read_digest(&self.root.join("stages").join(key))
    }

    /// Record a stage's layer under its chain key.
    pub fn record_stage(&self, key: &str, layer: &Digest) -> Result<(), String> {
        write_digest(&self.root.join("stages").join(key), layer)
    }

    /// Every entry, as `(key, digest)`, for `build prune`.
    pub fn entries(&self) -> Vec<(String, Digest)> {
        let mut found = Vec::new();
        for kind in ["steps", "stages"] {
            let directory = self.root.join(kind);
            let Ok(entries) = std::fs::read_dir(&directory) else { continue };
            for entry in entries.flatten() {
                let key = entry.file_name().to_string_lossy().into_owned();
                if let Some(digest) = read_digest(&entry.path()) {
                    found.push((format!("{kind}/{key}"), digest));
                }
            }
        }
        found.sort();
        found
    }

    /// Read the delta blob of an entry, as the layer a step's replay needs.
    pub fn layer_for(&self, digest: &Digest) -> Layer {
        Layer { digest: digest.clone(), size: 0, media_type: "application/vnd.oci.image.layer.v1.tar".to_string() }
    }

    /// Delete every entry, answering what was there (the blobs are the caller's to reclaim, because the
    /// cache does not know which of them an image also names).
    pub fn clear(&self) -> Result<Vec<(String, Digest)>, String> {
        let entries = self.entries();
        for kind in ["steps", "stages"] {
            let directory = self.root.join(kind);
            let _ = std::fs::remove_dir_all(&directory);
        }
        Ok(entries)
    }
}

/// The key of a step: the parent key, the instruction's text and whatever else the step reads.
///
/// SHA-256 over a length-prefixed rendering, so two different inputs cannot collide by concatenation
/// (`("ab", "c")` and `("a", "bc")` are different keys).
pub fn step_key(parent: &str, texts: &[String]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(parent.as_bytes());
    hasher.update([0u8]);
    for text in texts {
        hasher.update((text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// What one file in a stage's overlay looked like, which is how a step's delta is found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// The file's kind, mode, size and modification time — the same four things a `tar` header carries,
    /// so "what changed" and "what a layer would hold" are the same question.
    pub mode: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub kind: u8,
}

/// Every path in a stage's overlay, with the four things that say whether it changed.
///
/// The overlay's own markers are part of it: a whiteout node a step created is what a delta has to carry
/// to mean "this was deleted".
pub fn snapshot(upper: &Path) -> Result<BTreeMap<PathBuf, Stamp>, String> {
    use std::os::unix::fs::MetadataExt as _;
    let mut found = BTreeMap::new();
    let mut stack = vec![upper.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("cannot read '{}': {err}", directory.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|err| format!("cannot read '{}': {err}", directory.display()))?;
            let path = entry.path();
            let Ok(relative) = path.strip_prefix(upper) else { continue };
            let metadata = std::fs::symlink_metadata(&path)
                .map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
            let kind = metadata.file_type();
            let kind_code = if kind.is_dir() {
                b'd'
            } else if kind.is_symlink() {
                b'l'
            } else if kind.is_file() {
                b'f'
            } else {
                b'o'
            };
            found.insert(
                relative.to_path_buf(),
                Stamp { mode: metadata.mode(), size: metadata.size(), mtime_ns: metadata.mtime_nsec() + metadata.mtime() * 1_000_000_000, kind: kind_code },
            );
            if kind.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(found)
}

/// What a step changed: the entries to add (new or modified) and the paths to delete.
#[derive(Debug, Default)]
pub struct Delta {
    /// Added or modified paths, relative to the overlay.
    pub written: Vec<PathBuf>,
    /// Deleted paths — a file, or a directory and everything under it.
    pub removed: Vec<PathBuf>,
}

impl Delta {
    /// Whether the step changed nothing at all (a `RUN true`, an `ENV`).
    pub fn is_empty(&self) -> bool {
        self.written.is_empty() && self.removed.is_empty()
    }
}

/// What changed between two snapshots.
///
/// A path in `after` that is new or whose stamp differs is written; a path in `before` that is gone is a
/// deletion. A deleted directory **hides** its children, so only the topmost deleted path is listed —
/// otherwise a delta would name paths inside something it also deletes.
pub fn delta(before: &BTreeMap<PathBuf, Stamp>, after: &BTreeMap<PathBuf, Stamp>) -> Delta {
    let mut written: Vec<PathBuf> = after
        .iter()
        .filter(|(path, stamp)| before.get(*path) != Some(*stamp))
        .map(|(path, _)| path.clone())
        .collect();
    written.sort();
    let mut removed: Vec<PathBuf> = before
        .keys()
        .filter(|path| !after.contains_key(*path))
        .cloned()
        .collect();
    removed.sort();
    // Drop a removed child when its parent is removed too: one whiteout for the directory is the whole
    // story, and naming the child as well would be a second, redundant deletion.
    let mut topmost: Vec<PathBuf> = Vec::new();
    for path in removed {
        if !topmost.iter().any(|kept| path.starts_with(kept)) {
            topmost.push(path);
        }
    }
    Delta { written, removed: topmost }
}

impl BuildCache {
    /// Write a delta as a layer blob in the store: the entries the step wrote (with their modes) and one
    /// whiteout marker for each thing it deleted.
    pub fn store_delta(
        &self,
        store: &ImageStore,
        upper: &Path,
        delta: &Delta,
        owners: &BTreeMap<PathBuf, (u32, u32)>,
    ) -> Result<Option<Layer>, String> {
        let _ = self;
        if delta.is_empty() {
            // A step that changed nothing still gets an entry: otherwise a later build would run it again
            // for no reason. An empty tar is a valid layer, and replaying it does nothing.
            let digest = store.put_blob_bytes(&empty_tar())?;
            return Ok(Some(Layer { digest, size: 1024, media_type: "application/vnd.oci.image.layer.v1.tar".to_string() }));
        }
        let scratch = store.incoming_dir().join(format!("cache-{}.tar", uuid::Uuid::new_v4()));
        if let Some(parent) = scratch.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
        let file = std::fs::File::create(&scratch).map_err(|err| format!("cannot write {}: {err}", scratch.display()))?;
        let mut builder = tar::Builder::new(file);
        for relative in &delta.written {
            append_entry(&mut builder, upper, relative, owners)?;
        }
        for relative in &delta.removed {
            let name = relative.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            let marker = relative.parent().unwrap_or(Path::new("")).join(format!(".wh.{name}"));
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, &marker, std::io::empty())
                .map_err(|err| format!("cannot write the cache's whiteout for '{}': {err}", relative.display()))?;
        }
        let file = builder
            .into_inner()
            .map_err(|err| format!("cannot finish the cache's delta: {err}"))?;
        let size = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        file.sync_all().map_err(|err| format!("cannot flush the cache's delta: {err}"))?;
        drop(file);
        let digest = store.put_blob_from_reader(
            &mut std::fs::File::open(&scratch).map_err(|err| format!("cannot read '{}': {err}", scratch.display()))?,
        )?;
        let _ = std::fs::remove_file(&scratch);
        Ok(Some(Layer { digest, size, media_type: "application/vnd.oci.image.layer.v1.tar".to_string() }))
    }
}

/// One entry of a delta, written with the metadata the overlay carries.
fn append_entry(
    builder: &mut tar::Builder<std::fs::File>,
    upper: &Path,
    relative: &Path,
    owners: &BTreeMap<PathBuf, (u32, u32)>,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let source = upper.join(relative);
    let metadata = match std::fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        // A path the step wrote and then removed inside the same step: nothing to carry.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("cannot read '{}': {err}", source.display())),
    };
    let kind = metadata.file_type();
    let mut header = tar::Header::new_gnu();
    header.set_mode(metadata.mode() & 0o7777);
    header.set_mtime(metadata.mtime().max(0) as u64);
    let (uid, gid) = owners.get(relative).copied().unwrap_or((0, 0));
    header.set_uid(uid as u64);
    header.set_gid(gid as u64);
    if kind.is_dir() {
        header.set_size(0);
        header.set_entry_type(tar::EntryType::Directory);
        header.set_cksum();
        builder
            .append_data(&mut header, relative, std::io::empty())
            .map_err(|err| format!("cannot write the cache's entry for '{}': {err}", relative.display()))?;
        return Ok(());
    }
    if kind.is_symlink() {
        let target = std::fs::read_link(&source).map_err(|err| format!("cannot read the link {}: {err}", source.display()))?;
        header.set_size(0);
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_cksum();
        builder
            .append_link(&mut header, relative, target)
            .map_err(|err| format!("cannot write the cache's symlink for '{}': {err}", relative.display()))?;
        return Ok(());
    }
    if !kind.is_file() {
        // A whiteout node the step created: a marker, not a file's contents.
        let name = relative.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        if name.starts_with(".wh.") {
            header.set_size(0);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder
                .append_data(&mut header, relative, std::io::empty())
                .map_err(|err| format!("cannot write the cache's whiteout for '{}': {err}", relative.display()))?;
        }
        return Ok(());
    }
    header.set_size(metadata.size());
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    let mut file = std::fs::File::open(&source).map_err(|err| format!("cannot read '{}': {err}", source.display()))?;
    builder
        .append_data(&mut header, relative, &mut file)
        .map_err(|err| format!("cannot write the cache's entry for '{}': {err}", relative.display()))?;
    Ok(())
}

/// A tar with no entries: what a step that changed nothing is recorded as.
fn empty_tar() -> Vec<u8> {
    vec![0u8; 1024]
}

fn read_digest(path: &Path) -> Option<Digest> {
    let text = std::fs::read_to_string(path).ok()?;
    Digest::parse(text.trim()).ok()
}

fn write_digest(path: &Path, digest: &Digest) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
    }
    std::fs::write(path, format!("{digest}\n")).map_err(|err| format!("cannot write '{}': {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_key_follows_its_parent_and_its_text() {
        let first = step_key("base", &["RUN echo hi".to_string()]);
        assert_eq!(first, step_key("base", &["RUN echo hi".to_string()]), "the same inputs are the same key");
        assert_ne!(first, step_key("base", &["RUN echo bye".to_string()]));
        assert_ne!(first, step_key("other", &["RUN echo hi".to_string()]));
        // A different **split** of the same text is a different key: the pieces are length-prefixed, so
        // `("ab", "c")` cannot collide with `("a", "bc")`.
        assert_ne!(
            step_key("p", &["ab".to_string(), "c".to_string()]),
            step_key("p", &["a".to_string(), "bc".to_string()])
        );
    }

    #[test]
    fn a_delta_names_what_changed_and_deletes_what_went() {
        let mut before = BTreeMap::new();
        before.insert(PathBuf::from("kept"), Stamp { mode: 0o644, size: 1, mtime_ns: 1, kind: b'f' });
        before.insert(PathBuf::from("changed"), Stamp { mode: 0o644, size: 1, mtime_ns: 1, kind: b'f' });
        before.insert(PathBuf::from("gone/dir"), Stamp { mode: 0o755, size: 0, mtime_ns: 1, kind: b'd' });
        before.insert(PathBuf::from("gone/dir/file"), Stamp { mode: 0o644, size: 1, mtime_ns: 1, kind: b'f' });
        let mut after = before.clone();
        after.insert(PathBuf::from("changed"), Stamp { mode: 0o755, size: 2, mtime_ns: 2, kind: b'f' });
        after.insert(PathBuf::from("added"), Stamp { mode: 0o644, size: 1, mtime_ns: 3, kind: b'f' });
        after.remove(&PathBuf::from("gone/dir"));
        after.remove(&PathBuf::from("gone/dir/file"));
        let changed = delta(&before, &after);
        assert_eq!(changed.written, vec![PathBuf::from("added"), PathBuf::from("changed")]);
        assert_eq!(
            changed.removed,
            vec![PathBuf::from("gone/dir")],
            "the topmost deleted path only: one whiteout removes the directory and everything under it"
        );
        assert!(!changed.is_empty());
        assert!(delta(&before, &before).is_empty(), "an unchanged step changed nothing");
    }
}
