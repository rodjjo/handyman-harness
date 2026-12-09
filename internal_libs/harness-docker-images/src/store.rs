//! The store itself: content-addressed blobs, one catalogue document per image, and the reference
//! bookkeeping between them.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::digest::Digest;
use crate::image::{ImageDocument, ImageRef};

/// Where a blob lands before it is renamed into place. The name is unique per write, so two pulls of
/// the same layer cannot collide on it, and a killed harness leaves files here that
/// [`ImageStore::sweep_incoming`] removes at the next start.
const INCOMING: &str = "incoming";

/// The container image store, rooted at `<db>/container-images` by default.
///
/// Nothing is created until something is written, so a harness that never pulls an image has an empty
/// directory rather than a tree nobody asked for. Every write is a temporary file followed by a
/// rename, which is what makes "a blob is either absent or exactly the bytes it is named for" true
/// even across a crash.
#[derive(Debug, Clone)]
pub struct ImageStore {
    root: PathBuf,
}

impl ImageStore {
    /// A store rooted at `root` (its directories appear with the first write).
    pub fn new(root: impl Into<PathBuf>) -> ImageStore {
        ImageStore { root: root.into() }
    }

    /// The store's root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/blobs`.
    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs").join(crate::digest::ALGORITHM)
    }

    /// `<root>/images` — the catalogue.
    pub fn images_dir(&self) -> PathBuf {
        self.root.join("images").join(crate::digest::ALGORITHM)
    }

    /// `<root>/incoming` — where partial downloads live.
    pub fn incoming_dir(&self) -> PathBuf {
        self.root.join(INCOMING)
    }

    /// A **staging path** under [`incoming_dir`](Self::incoming_dir), with the directory created.
    ///
    /// Every writer that needs a scratch file goes through here rather than joining the directory itself,
    /// because `incoming/` does **not** exist until something first writes there: a build whose base image
    /// came from the network never touched this store at all, and the write then failed with
    /// *"the built image archive '…/incoming/buildkit-….tar' cannot be written: No such file or directory
    /// (os error 2)"* — on a deployment where nothing had been pulled or loaded yet.
    pub fn incoming_file(&self, name: &str) -> Result<PathBuf, String> {
        let directory = self.incoming_dir();
        std::fs::create_dir_all(&directory)
            .map_err(|err| format!("cannot create '{}': {err}", directory.display()))?;
        Ok(directory.join(name))
    }

    /// Where a blob's bytes are, whether or not it is there.
    pub fn blob_path(&self, digest: &Digest) -> PathBuf {
        self.blobs_dir().join(digest.hex())
    }

    /// `<root>/unpacked/sha256/<id>` — where an image's **flattened tree** lives once something has
    /// unpacked it (a container's overlay lower, and what `COPY --from` reads).
    ///
    /// The layout is the store's, so the one place that names it is the store: the manager unpacks a
    /// container's image here, and the build unpacks an intermediate stage's here.
    pub fn unpacked_tree(&self, image: &crate::ImageDocument) -> PathBuf {
        self.root.join("unpacked").join(crate::digest::ALGORITHM).join(image.id.hex())
    }

    /// Where an image's document is, whether or not it is there.
    pub fn image_path(&self, digest: &Digest) -> PathBuf {
        self.images_dir().join(format!("{}.yaml", digest.hex()))
    }

    // ------------------------------------------------------------------ blobs

    /// Store some bytes and answer the digest they are named for.
    pub fn put_blob_bytes(&self, bytes: &[u8]) -> Result<Digest, String> {
        let digest = Digest::of_bytes(bytes);
        if self.has_blob(&digest) {
            // Content addressing means the bytes cannot differ: a re-pull of the same layer costs a
            // hash and no write at all.
            return Ok(digest);
        }
        let mut writer = self.begin_blob()?;
        if let Err(err) = writer.write(bytes) {
            writer.abandon();
            return Err(err);
        }
        writer.finish().map(|_| digest)
    }

    /// Store everything a reader yields, **hashing as it arrives** so a multi-gigabyte layer is never
    /// held in memory.
    ///
    /// The bytes land in [`incoming_dir`](Self::incoming_dir) first and are renamed only once their
    /// digest is known and the file is complete: a connection that dies mid-layer leaves a file under
    /// `incoming/`, never a blob that lies about its contents.
    pub fn put_blob_from_reader(&self, reader: &mut impl Read) -> Result<Digest, String> {
        let mut writer = self.begin_blob()?;
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if let Err(err) = writer.write(&buffer[..read]) {
                        writer.abandon();
                        return Err(err);
                    }
                }
                Err(err) => {
                    let message = format!("cannot read the layer: {err}");
                    writer.abandon();
                    return Err(message);
                }
            }
        }
        writer.finish().map(|(digest, _)| digest)
    }

    /// Start a blob whose bytes arrive in pieces — what the registry client needs, because an HTTP body
    /// is a stream of chunks and the digest is only known once the last one has been hashed.
    ///
    /// The file is created under [`incoming_dir`](Self::incoming_dir) and nothing appears in the store
    /// until [`BlobWriter::finish`]; a writer dropped without finishing takes its partial file with it.
    pub fn begin_blob(&self) -> Result<BlobWriter<'_>, String> {
        std::fs::create_dir_all(self.incoming_dir())
            .map_err(|err| format!("cannot create '{}': {err}", self.incoming_dir().display()))?;
        let partial = self.incoming_dir().join(format!("{}.part", uuid::Uuid::new_v4()));
        let file = std::fs::File::create(&partial)
            .map_err(|err| format!("cannot create '{}': {err}", partial.display()))?;
        use sha2::Digest as _;
        Ok(BlobWriter { store: self, partial, file: Some(file), hasher: sha2::Sha256::new(), written: 0 })
    }

    /// Whether a blob is present.
    pub fn has_blob(&self, digest: &Digest) -> bool {
        self.blob_path(digest).is_file()
    }

    /// A blob's size on disk.
    pub fn blob_size(&self, digest: &Digest) -> Result<u64, String> {
        let path = self.blob_path(digest);
        std::fs::metadata(&path)
            .map(|meta| meta.len())
            .map_err(|err| format!("the blob {digest} is not in the store: {err}"))
    }

    /// Open a blob for reading (unpacking a layer, serving a registry response).
    pub fn open_blob(&self, digest: &Digest) -> Result<std::fs::File, String> {
        let path = self.blob_path(digest);
        std::fs::File::open(&path).map_err(|err| format!("the blob {digest} is not in the store: {err}"))
    }

    /// Read a blob back and check it against its name, answering its size.
    ///
    /// This is the store's own integrity check — the one a pull runs before it commits a blob, and the
    /// one a later verification sweep runs — and it is the reason a truncated download cannot become an
    /// image that fails mysteriously at container-create time.
    pub fn verify_blob(&self, digest: &Digest) -> Result<u64, String> {
        let path = self.blob_path(digest);
        let mut file = self.open_blob(digest)?;
        let actual = Digest::of_reader(&mut file)?;
        if actual != *digest {
            return Err(format!("the blob {digest} does not hash to its name (it is {actual})"));
        }
        std::fs::metadata(&path).map(|meta| meta.len()).map_err(|err| format!("cannot read '{}': {err}", path.display()))
    }

    /// Remove one blob regardless of who references it.
    pub fn remove_blob(&self, digest: &Digest) -> Result<bool, String> {
        let path = self.blob_path(digest);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(format!("cannot remove '{}': {err}", path.display())),
        }
    }

    /// The bytes every blob occupies — the honest number for "what this store costs", because a layer
    /// two images share is one file.
    pub fn blob_bytes(&self) -> Result<u64, String> {
        let entries = match std::fs::read_dir(self.blobs_dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(format!("cannot read '{}': {err}", self.blobs_dir().display())),
        };
        let mut total = 0;
        for entry in entries.flatten() {
            if entry.file_type().map(|kind| kind.is_file()).unwrap_or(false) {
                total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            }
        }
        Ok(total)
    }

    /// Delete every partial download left by a pull that did not finish.
    ///
    /// Called once at start-up, **before** any pull: a file under `incoming/` only belongs to a live
    /// download, so removing one while a pull is running would sabotage it.
    pub fn sweep_incoming(&self) -> Result<usize, String> {
        let entries = match std::fs::read_dir(self.incoming_dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(format!("cannot read '{}': {err}", self.incoming_dir().display())),
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            // A partial download is a file; `docker load` stages an archive in a directory of its own, and
            // a killed import leaves that behind. Both are this directory's to clear.
            let cleared = match entry.file_type() {
                Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path).is_ok(),
                _ => std::fs::remove_file(&path).is_ok(),
            };
            if cleared {
                removed += 1;
            }
        }
        if removed > 0 {
            harness_log::info(
                "harness-docker-images",
                format!("removed {removed} partial image download(s) left by a previous run"),
            );
        }
        Ok(removed)
    }

    // ------------------------------------------------------------------ the catalogue

    /// Write an image into the catalogue, after checking that every blob it names is present.
    ///
    /// The order is the whole point of the design: a pull stores blobs first and calls this last, so an
    /// image document that exists is an image whose bytes are all there. A layer that declares a size is
    /// also checked against the file's, which catches a truncated blob that a wrong digest alone would
    /// only catch on read.
    pub fn put_image(&self, document: &ImageDocument) -> Result<(), String> {
        for blob in document.blobs() {
            if !self.has_blob(blob) {
                return Err(format!("the image {} names the blob {blob}, which is not in the store", document.id));
            }
        }
        for layer in &document.layers {
            if layer.size > 0 {
                let actual = self.blob_size(&layer.digest)?;
                if actual != layer.size {
                    return Err(format!(
                        "the layer {} is {actual} bytes in the store but the image declares {}",
                        layer.digest,
                        layer.size
                    ));
                }
            }
        }
        // **An image that names no reference must not take the references away** from the image already
        // stored under the same digest: the bytes are identical, so a writer that has no tag to give (an
        // untagged `docker build`, an OCI archive whose descriptor carries no `ref.name`) is adding the
        // image, not retiring the names the operator gave it. Measured: `docker build -t tag:1 .`
        // followed by `docker build .` left the store holding that image with **no** tag, so
        // `docker images` listed nothing at all — the untagged import overwrote the document.
        if document.refs.is_empty() {
            if let Ok(existing) = self.get_image(&document.id) {
                if !existing.refs.is_empty() {
                    let mut merged = document.clone();
                    merged.refs = existing.refs;
                    return self.write_document(&merged);
                }
            }
        }
        self.write_document(document)
    }

    /// Every image in the catalogue, newest first (the order the listing wants), skipping any document
    /// that cannot be read — with a line in the log, because a skipped image the operator can see
    /// nothing about is worse than a listed one.
    pub fn list_images(&self) -> Result<Vec<ImageDocument>, String> {
        let entries = match std::fs::read_dir(self.images_dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("cannot read '{}': {err}", self.images_dir().display())),
        };
        let mut images = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !name.ends_with(".yaml") {
                continue;
            }
            match self.read_document(&entry.path()) {
                Ok(document) => images.push(document),
                Err(err) => harness_log::warn("harness-docker-images", format!("skipping '{name}': {err}")),
            }
        }
        images.sort_by(|a, b| b.pulled_at.cmp(&a.pulled_at).then_with(|| a.id.cmp(&b.id)));
        Ok(images)
    }

    /// One image by digest.
    pub fn get_image(&self, digest: &Digest) -> Result<ImageDocument, String> {
        let path = self.image_path(digest);
        if !path.is_file() {
            return Err(format!("no image {digest} is in the store"));
        }
        self.read_document(&path)
    }

    /// Whether an image is in the catalogue.
    pub fn has_image(&self, digest: &Digest) -> bool {
        self.image_path(digest).is_file()
    }

    /// Point a tag at an image, answering the digest it moved from when it was pointing elsewhere.
    ///
    /// A tag is a property of the catalogue, not of the registry: moving `alpine:3.20` writes two
    /// documents (the one that loses the tag and the one that gains it). A crash between them leaves
    /// the tag on both, which [`resolve_reference`](Self::resolve_reference) settles in favour of the
    /// newer image and reports.
    pub fn add_ref(&self, digest: &Digest, reference: ImageRef) -> Result<Option<Digest>, String> {
        let mut target = self.get_image(digest)?;
        let moved_from = match self.resolve_reference(&reference)? {
            Some(existing) if existing == *digest => None,
            Some(existing) => {
                let mut previous = self.get_image(&existing)?;
                previous.remove_ref(&reference);
                self.write_document(&previous)?;
                Some(existing)
            }
            None => None,
        };
        if target.add_ref(reference.clone()) {
            self.write_document(&target)?;
            if let Some(previous) = &moved_from {
                harness_log::info(
                    "harness-docker-images",
                    format!("'{reference}' now points at {} (it pointed at {previous})", target.id),
                );
            }
        }
        Ok(moved_from)
    }

    /// Remove a tag from whichever image holds it, answering that image's digest.
    pub fn remove_ref(&self, reference: &ImageRef) -> Result<Option<Digest>, String> {
        match self.resolve_reference(reference)? {
            Some(digest) => {
                let mut document = self.get_image(&digest)?;
                document.remove_ref(reference);
                self.write_document(&document)?;
                Ok(Some(digest))
            }
            None => Ok(None),
        }
    }

    /// The registries an operator declared for this deployment (`<root>/registries.yml`, §8.1).
    ///
    /// Read **per pull** rather than cached: an entry edited from the settings modal takes effect on the
    /// next pull, which is what an operator who has just fixed a token expects.
    pub fn registries(&self) -> Result<crate::registries::RegistryList, String> {
        crate::registries::RegistryList::load(&self.root.join("registries.yml"))
    }

    /// Whether this deployment may reach the registry a reference names (`specs/feature-sandboxed-containers.md`
    /// §13.9): **an air-gapped deployment can refuse a registry its operator did not declare.**
    ///
    /// The rule is deliberately conditional. An **empty** `registries.yml` gates nothing — a deployment
    /// that pulls only public images declares nothing, and inventing a default (Docker Hub and no other)
    /// would break a working deployment the day this landed. A **non-empty** list is a declaration: the
    /// registries it names are the ones this deployment talks to, and anything else is refused with a
    /// sentence naming the host and the file that would allow it — before any network work happens.
    pub fn registry_gate(&self, reference: &ImageRef) -> Result<(), String> {
        let host = crate::registry::api_host(reference);
        let list = self.registries()?;
        if list.registries.is_empty() || list.for_host(&host).is_some() {
            return Ok(());
        }
        Err(format!(
            "this deployment talks only to the registries its operator declared, and '{host}' is not one of them;              add it to '{}' (with its credentials, when it wants them) to allow it",
            self.root.join("registries.yml").display()
        ))
    }

    /// The credentials to send to the registry a reference names, when the deployment declared any.
    ///
    /// `None` is "nothing private": a public pull sends no authorization, which is what an anonymous
    /// Docker Hub pull does. The host matched is the one the requests actually go to, so an entry for
    /// `docker.io` covers `registry-1.docker.io`.
    pub fn credentials_for(&self, reference: &ImageRef) -> Option<crate::registry::RegistryCredentials> {
        let host = crate::registry::api_host(reference);
        match self.registries() {
            Ok(list) => list.for_host(&host).and_then(|entry| entry.credentials(|name| std::env::var(name).ok())),
            Err(err) => {
                // A registries file that cannot be read is worth a line, but it must not make every pull
                // impossible: the pull continues anonymously, and a registry that wanted credentials
                // answers its own refusal.
                harness_log::warn("harness-docker-images", format!("the registry list could not be read: {err}"));
                None
            }
        }
    }

    /// The image a client's **selector** names: a digest, a tag, or a digest-shaped string.
    ///
    /// `docker` puts whichever the person typed where a tag would go: `docker run sha256:<hex>` is a
    /// perfectly ordinary command, and `ImageRef::parse` reads it as the repository `sha256` with a
    /// hexadecimal tag — which resolves to nothing at all. That is not a hypothetical: it is what a real
    /// agent hit on its first `container_create`, with a digest `container_images` had just listed for it.
    /// A digest is a different kind of thing, and the text says which one it is, so it is tried first.
    pub fn resolve_selector(&self, selector: &str) -> Result<Option<Digest>, String> {
        if let Ok(digest) = Digest::parse(selector) {
            // A digest that is not in the store is "no such image", not a parse failure: the client
            // named real bytes that nobody has pulled.
            return Ok(if self.has_image(&digest) { Some(digest) } else { None });
        }
        let reference = ImageRef::parse(selector)?;
        self.resolve_reference(&reference)
    }

    /// The image a tag points at.
    pub fn resolve_reference(&self, reference: &ImageRef) -> Result<Option<Digest>, String> {
        let mut holders: Vec<(String, Digest)> = Vec::new();
        for image in self.list_images()? {
            if image.has_ref(reference) {
                holders.push((image.pulled_at.clone(), image.id));
            }
        }
        // Newest wins, and the operator is told: a tag on two images is the trace of an interrupted
        // move, not something to resolve silently in whichever order the directory happened to list.
        holders.sort();
        if holders.len() > 1 {
            harness_log::warn(
                "harness-docker-images",
                format!(
                    "'{reference}' is claimed by {} images; using the newest ({})",
                    holders.len(),
                    holders.last().expect("a holder").1
                ),
            );
        }
        Ok(holders.last().map(|(_, digest)| digest.clone()))
    }

    /// Every image whose repository a wildcard names (`repo:*`, or `*` for all of them).
    pub fn images_in_repository(&self, repository: &str) -> Result<Vec<ImageDocument>, String> {
        Ok(self
            .list_images()?
            .into_iter()
            .filter(|image| repository == "*" || image.refs.iter().any(|reference| reference.repository() == repository))
            .collect())
    }

    /// Remove an image's document. Its blobs stay until [`garbage_collect`](Self::garbage_collect),
    /// because another image may be sharing them.
    pub fn remove_image(&self, digest: &Digest) -> Result<bool, String> {
        let path = self.image_path(digest);
        match std::fs::remove_file(&path) {
            Ok(()) => {
                harness_log::info("harness-docker-images", format!("removed the image {digest}"));
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(format!("cannot remove '{}': {err}", path.display())),
        }
    }

    /// Delete every blob no image in the catalogue names, answering what was removed and its **size**.
    ///
    /// The reference count is the catalogue itself — one scan of a directory rather than a table that
    /// can drift out of step with it (the whole reason a shared layer is safe to delete only here). The
    /// size is what the caller reports back: `docker build prune` answers with the space it reclaimed.
    pub fn garbage_collect(&self) -> Result<Vec<(Digest, u64)>, String> {
        let mut referenced: BTreeSet<Digest> = BTreeSet::new();
        for image in self.list_images()? {
            for blob in image.blobs() {
                referenced.insert(blob.clone());
            }
        }
        let entries = match std::fs::read_dir(self.blobs_dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("cannot read '{}': {err}", self.blobs_dir().display())),
        };
        let mut removed = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let digest = match Digest::parse(&name) {
                Ok(digest) => digest,
                Err(err) => {
                    harness_log::warn("harness-docker-images", format!("ignoring '{name}' in the blob directory: {err}"));
                    continue;
                }
            };
            if referenced.contains(&digest) {
                continue;
            }
            let size = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            if self.remove_blob(&digest)? {
                removed.push((digest, size));
            }
        }
        if !removed.is_empty() {
            harness_log::info(
                "harness-docker-images",
                format!("garbage collection removed {} unreferenced blob(s)", removed.len()),
            );
        }
        Ok(removed)
    }

    // ------------------------------------------------------------------ internals

    /// Write one document with a rename, so a reader never sees a half-written catalogue entry.
    fn write_document(&self, document: &ImageDocument) -> Result<(), String> {
        std::fs::create_dir_all(self.images_dir())
            .map_err(|err| format!("cannot create '{}': {err}", self.images_dir().display()))?;
        let text = serde_yaml::to_string(document).map_err(|err| format!("cannot serialize the image {}: {err}", document.id))?;
        let target = self.image_path(&document.id);
        let partial = self.images_dir().join(format!(".{}.part", document.id.hex()));
        std::fs::write(&partial, text).map_err(|err| format!("cannot write '{}': {err}", partial.display()))?;
        std::fs::rename(&partial, &target).map_err(|err| format!("cannot write '{}': {err}", target.display()))
    }

    /// Read one document, refusing one whose id does not match the file it is in — a copied or renamed
    /// file is a mistake worth naming rather than an image with two identities.
    fn read_document(&self, path: &Path) -> Result<ImageDocument, String> {
        let text = std::fs::read_to_string(path).map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
        let document: ImageDocument =
            serde_yaml::from_str(&text).map_err(|err| format!("'{}' is not a valid image document: {err}", path.display()))?;
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
            if stem != document.id.hex() {
                return Err(format!("'{}' holds the image {}", path.display(), document.id));
            }
        }
        Ok(document)
    }
}

/// A blob being written: chunks in, digest out, and nothing in the store until it is finished.
pub struct BlobWriter<'a> {
    store: &'a ImageStore,
    partial: PathBuf,
    file: Option<std::fs::File>,
    hasher: sha2::Sha256,
    written: u64,
}

impl BlobWriter<'_> {
    /// Add the next piece of the blob.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        use sha2::Digest as _;
        self.hasher.update(bytes);
        let file = self.file.as_mut().expect("the writer is not finished");
        file.write_all(bytes).map_err(|err| format!("cannot write '{}': {err}", self.partial.display()))?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// How many bytes have arrived.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Close the blob: answer its digest and its length, and put it in the store.
    ///
    /// A blob that is already there is not written a second time — the incoming file is simply dropped,
    /// which is what makes a re-pull of an image cost a hash per layer and no writes at all.
    pub fn finish(mut self) -> Result<(Digest, u64), String> {
        use sha2::Digest as _;
        let digest = Digest::parse(&format!("{:x}", self.hasher.clone().finalize())).expect("a sha256 of our own");
        let written = self.written;
        self.file = None;
        if self.store.has_blob(&digest) {
            let _ = std::fs::remove_file(&self.partial);
            return Ok((digest, written));
        }
        std::fs::create_dir_all(self.store.blobs_dir())
            .map_err(|err| format!("cannot create '{}': {err}", self.store.blobs_dir().display()))?;
        let target = self.store.blob_path(&digest);
        std::fs::rename(&self.partial, &target)
            .map_err(|err| format!("cannot adopt '{}': {err}", target.display()))?;
        protect(&target);
        Ok((digest, written))
    }

    /// Give up on the blob and remove the partial file.
    pub fn abandon(mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.partial);
    }
}

/// Take the write bit off a blob: its name is its content, so nothing — not a container, not the
/// operator's `rm` habit — should be editing it in place.
fn protect(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageConfig, Layer, Platform};
    use crate::scratch;

    /// A layer of `size` bytes of `fill`, stored, with the document's view of it.
    fn a_layer(store: &ImageStore, fill: u8, size: usize) -> (Layer, String) {
        let bytes = vec![fill; size];
        let digest = store.put_blob_bytes(&bytes).expect("a blob");
        let media_type = "application/vnd.oci.image.layer.v1.tar+gzip".to_string();
        (Layer { digest, size: size as u64, media_type }, format!("{fill}"))
    }

    /// An image whose every blob is stored, so it can go into the catalogue.
    fn an_image(store: &ImageStore, tag: &str, body: &[u8], fills: &[(u8, usize)]) -> ImageDocument {
        let config = store.put_blob_bytes(body).expect("a config blob");
        let layers: Vec<Layer> = fills.iter().map(|(fill, size)| a_layer(store, *fill, *size).0).collect();
        let mut document = ImageDocument::new(
            crate::digest::Digest::of_bytes(format!("manifest:{tag}:{fills:?}").as_bytes()),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            config,
            ImageConfig { cmd: vec!["/bin/true".to_string()], ..ImageConfig::default() },
            layers,
            "docker.io",
        );
        document.add_ref(ImageRef::parse(tag).expect("a reference"));
        document
    }

    #[test]
    fn a_blob_is_stored_under_the_digest_of_its_bytes() {
        let root = scratch("blob-naming");
        let store = ImageStore::new(&root);
        let digest = store.put_blob_bytes(b"a layer's bytes").expect("a blob");
        assert_eq!(digest, crate::digest::Digest::of_bytes(b"a layer's bytes"));
        assert_eq!(store.blob_path(&digest), root.join("blobs/sha256").join(digest.hex()));
        assert!(store.blob_path(&digest).is_file());
        assert_eq!(store.verify_blob(&digest).expect("it verifies"), 15);
        assert_eq!(std::fs::read(store.blob_path(&digest)).expect("the bytes"), b"a layer's bytes");
        assert!(store.has_blob(&digest));

        // A digest the store does not have is an error that names it, not a panic.
        let missing = crate::digest::Digest::of_bytes(b"never pulled");
        assert!(store.verify_blob(&missing).expect_err("it is absent").contains("not in the store"));
        assert!(!store.has_blob(&missing));
    }

    #[test]
    fn a_re_pull_of_the_same_layer_writes_nothing_at_all() {
        let root = scratch("re-put");
        let store = ImageStore::new(&root);
        let bytes = vec![7u8; 64 * 1024];
        let first = store.put_blob_bytes(&bytes).expect("a blob");
        let written = std::fs::metadata(store.blob_path(&first)).expect("the blob").modified().expect("a time");

        // Hash the same bytes again through the streaming path, which is what a pull uses.
        let mut cursor = std::io::Cursor::new(bytes.clone());
        let second = store.put_blob_from_reader(&mut cursor).expect("the same blob");
        assert_eq!(first, second);
        let after = std::fs::metadata(store.blob_path(&second)).expect("the blob").modified().expect("a time");
        assert_eq!(written, after, "the blob was not rewritten");
        assert_eq!(std::fs::read_dir(store.blobs_dir()).expect("the directory").count(), 1);
        assert_eq!(std::fs::read_dir(store.incoming_dir()).map(|dir| dir.count()).unwrap_or(0), 0, "no partial file is left");
    }

    #[test]
    fn a_blob_is_read_only_once_it_is_written() {
        let root = scratch("read-only");
        let store = ImageStore::new(&root);
        let digest = store.put_blob_bytes(b"immutable").expect("a blob");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(store.blob_path(&digest)).expect("the blob").permissions().mode();
            assert_eq!(mode & 0o222, 0, "no write bit is left");
        }
    }

    #[test]
    fn a_corrupt_blob_is_caught_when_it_is_read_back() {
        let root = scratch("corrupt");
        let store = ImageStore::new(&root);
        let digest = store.put_blob_bytes(b"the real bytes").expect("a blob");
        // Exactly the corruption content addressing exists for: the file is renamed or edited so its
        // name no longer describes it.
        let path = store.blob_path(&digest);
        let mut permissions = std::fs::metadata(&path).expect("the blob").permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            permissions.set_mode(0o644);
        }
        std::fs::set_permissions(&path, permissions).expect("writable again");
        std::fs::write(&path, b"tampered").expect("the corruption");
        let refused = store.verify_blob(&digest).expect_err("it must be refused");
        assert!(refused.contains("does not hash to its name"), "{refused}");
    }

    #[test]
    fn a_download_that_dies_leaves_no_blob_and_no_partial_file() {
        let root = scratch("partial");
        let store = ImageStore::new(&root);
        /// A reader that yields bytes and then fails, as a dropped connection does.
        struct Dying(std::io::Cursor<Vec<u8>>, bool);
        impl Read for Dying {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let read = self.0.read(buffer)?;
                if read == 0 && !self.1 {
                    self.1 = true;
                    return Err(std::io::Error::other("the connection dropped"));
                }
                Ok(read)
            }
        }
        let mut reader = Dying(std::io::Cursor::new(vec![9u8; 4096]), false);
        let refused = store.put_blob_from_reader(&mut reader).expect_err("the download failed");
        assert!(refused.contains("connection dropped"), "{refused}");
        assert_eq!(std::fs::read_dir(store.blobs_dir()).map(|dir| dir.count()).unwrap_or(0), 0, "no blob exists");
        assert_eq!(std::fs::read_dir(store.incoming_dir()).expect("incoming").count(), 0, "the partial file is gone");
    }

    /// An image put in **without** a reference keeps the references the store already has for it.
    ///
    /// Regression: `docker build -t tag:1 .` and then the same build with no `-t` left the image in the
    /// catalogue with **no** tag at all, so `docker images` listed nothing — the untagged import wrote
    /// its reference-less document over the tagged one, and the two describe the same bytes.
    /// A staging path under `incoming/` **creates the directory**, because it does not exist until
    /// something first writes there.
    ///
    /// Regression: the BuildKit import wrote its OCI archive straight into `incoming/`, and on a
    /// deployment where nothing had been pulled or loaded the build failed with *"the built image archive
    /// '…/incoming/buildkit-….tar' cannot be written: No such file or directory (os error 2)"*. With the
    /// base image coming from the network (`--buildkit-pull-through`, the default) the harness store is
    /// never touched before that write, so a fresh deployment hits it every time.
    #[test]
    fn a_staging_file_creates_the_incoming_directory() {
        let root = scratch("incoming-file");
        let store = ImageStore::new(&root);
        assert!(!store.incoming_dir().exists(), "the store starts with no incoming directory");

        let path = store.incoming_file("buildkit-test.tar").expect("a staging path");
        assert!(store.incoming_dir().is_dir(), "asking for one creates the directory");
        assert_eq!(path, store.incoming_dir().join("buildkit-test.tar"));
        std::fs::write(&path, b"an archive").expect("the staging file is writable");
        assert_eq!(std::fs::read(&path).expect("what was written"), b"an archive");
    }

    #[test]
    fn putting_an_image_without_a_reference_keeps_the_references_it_already_has() {
        let root = scratch("put-keeps-refs");
        let store = ImageStore::new(&root);
        let tagged = an_image(&store, "keeps:1", b"a config", &[(7, 32)]);
        store.put_image(&tagged).expect("the tagged image goes in");

        // The same image, as an untagged build presents it: identical bytes, no reference at all.
        let mut untagged = tagged.clone();
        untagged.refs.clear();
        store.put_image(&untagged).expect("the untagged write is accepted");

        let stored = store.get_image(&tagged.id).expect("the stored image");
        assert_eq!(stored.refs, tagged.refs, "the tag the operator gave it survives");
        assert_eq!(
            store.resolve_reference(&ImageRef::parse("keeps:1").expect("a reference")).expect("a lookup"),
            Some(tagged.id.clone()),
            "and the tag still resolves to it"
        );

        // A document that **does** name a reference is trusted as written (a tag move is the caller's
        // business, not this function's).
        let mut retagged = tagged.clone();
        retagged.refs = vec![ImageRef::parse("keeps:2").expect("a reference")];
        store.put_image(&retagged).expect("the retag goes in");
        assert_eq!(
            store.get_image(&tagged.id).expect("the stored image").refs,
            retagged.refs,
            "a named reference replaces the list, as before"
        );
    }

    #[test]
    fn an_image_needs_every_blob_it_names_before_it_enters_the_catalogue() {
        let root = scratch("missing-blob");
        let store = ImageStore::new(&root);
        // A document whose layers were never stored: what a pull would produce if it committed early.
        let orphan = ImageDocument::new(
            crate::digest::Digest::of_bytes(b"a manifest"),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            crate::digest::Digest::of_bytes(b"a config"),
            ImageConfig::default(),
            vec![Layer {
                digest: crate::digest::Digest::of_bytes(b"a layer"),
                size: 7,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            }],
            "docker.io",
        );
        let refused = store.put_image(&orphan).expect_err("a blob is missing");
        assert!(refused.contains("which is not in the store"), "{refused}");
        assert!(!store.has_image(&orphan.id));
        assert_eq!(store.list_images().expect("the catalogue"), Vec::new());

        // The same document with its blobs stored goes in, and the catalogue has one file — the write
        // is a rename, so no partial document is ever listed.
        let config = store.put_blob_bytes(b"a config").expect("the config");
        let layer = store.put_blob_bytes(b"a layer").expect("the layer");
        assert_eq!(config, orphan.config);
        assert_eq!(layer, orphan.layers[0].digest);
        store.put_image(&orphan).expect("the image");
        assert!(store.has_image(&orphan.id));
        assert_eq!(store.get_image(&orphan.id).expect("the image"), orphan);
        assert_eq!(std::fs::read_dir(store.images_dir()).expect("the catalogue").count(), 1);
    }

    #[test]
    fn a_truncated_layer_is_refused_even_when_its_digest_matches_nothing_else() {
        let root = scratch("truncated");
        let store = ImageStore::new(&root);
        let config = store.put_blob_bytes(b"a config").expect("the config");
        let layer = store.put_blob_bytes(b"0123456789").expect("the layer");
        let mut document = ImageDocument::new(
            crate::digest::Digest::of_bytes(b"a manifest"),
            "application/vnd.oci.image.manifest.v1+json",
            Platform::host(),
            config,
            ImageConfig::default(),
            vec![Layer { digest: layer, size: 999, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string() }],
            "docker.io",
        );
        let refused = store.put_image(&document).expect_err("the size disagrees");
        assert!(refused.contains("bytes in the store but the image declares"), "{refused}");
        // The declared size is what a registry reported; a correct one is accepted.
        document.layers[0].size = 10;
        store.put_image(&document).expect("the image");
    }

    #[test]
    fn a_tag_moves_between_images_and_reports_where_it_was() {
        let root = scratch("tag-move");
        let store = ImageStore::new(&root);
        let first = an_image(&store, "alpine:3.20", b"config one", &[(1, 16)]);
        let second = an_image(&store, "alpine:3.21", b"config two", &[(2, 16)]);
        store.put_image(&first).expect("the first image");
        store.put_image(&second).expect("the second image");
        assert_eq!(store.resolve_reference(&ImageRef::parse("alpine:3.20").expect("a reference")).expect("resolve"), Some(first.id.clone()));

        // The whole point of a tag: the same name now means different bytes, and the caller is told
        // which image lost it.
        let moved = store.add_ref(&second.id, ImageRef::parse("alpine:3.20").expect("a reference")).expect("the move");
        assert_eq!(moved, Some(first.id.clone()));
        assert_eq!(store.resolve_reference(&ImageRef::parse("alpine:3.20").expect("a reference")).expect("resolve"), Some(second.id.clone()));
        assert!(!store.get_image(&first.id).expect("the first image").has_ref(&ImageRef::parse("alpine:3.20").expect("a reference")));
        assert!(store.get_image(&second.id).expect("the second image").has_ref(&ImageRef::parse("alpine:3.21").expect("a reference")));

        // Removing a tag leaves the image; removing it from nowhere is not an error.
        assert_eq!(store.remove_ref(&ImageRef::parse("alpine:3.20").expect("a reference")).expect("the removal"), Some(second.id.clone()));
        assert_eq!(store.resolve_reference(&ImageRef::parse("alpine:3.20").expect("a reference")).expect("resolve"), None);
        assert!(store.remove_ref(&ImageRef::parse("nobody:here").expect("a reference")).expect("the removal").is_none());
    }

    #[test]
    fn a_selector_finds_an_image_by_its_digest_as_well_as_by_its_tag() {
        // What `docker run <digest>` and a real agent's `container_create` both send. `ImageRef::parse`
        // reads `sha256:<hex>` as the repository `sha256` with a hexadecimal tag, which resolves to
        // nothing — so a digest has to be recognised as one before a reference is tried.
        let root = scratch("selector");
        let store = ImageStore::new(&root);
        let image = an_image(&store, "alpine:3.20", b"config", &[(5, 8)]);
        store.put_image(&image).expect("the image");

        assert_eq!(store.resolve_selector(&image.id.to_string()).expect("resolve"), Some(image.id.clone()));
        assert_eq!(store.resolve_selector("alpine:3.20").expect("resolve"), Some(image.id.clone()));
        // The completed spelling a store records and the bare one a person types are the same image.
        assert_eq!(
            store.resolve_selector("docker.io/library/alpine:3.20").expect("resolve"),
            Some(image.id.clone())
        );

        // A digest nobody pulled is "no such image", not a parse failure — and neither is a tag.
        let absent = Digest::of_bytes(b"bytes nobody has");
        assert_eq!(store.resolve_selector(&absent.to_string()).expect("resolve"), None);
        assert_eq!(store.resolve_selector("nobody:here").expect("resolve"), None);
        // Text that is neither stays the parse error it always was.
        assert!(store.resolve_selector("Alpine:3.20").is_err());
        assert!(store.resolve_selector("").is_err());
    }

    #[test]
    fn a_tag_claimed_by_two_images_resolves_to_the_newest_one() {
        let root = scratch("tag-crash");
        let store = ImageStore::new(&root);
        // What a crash between the two document writes of a move leaves behind: both hold the tag.
        let mut older = an_image(&store, "app:v1", b"config one", &[(3, 8)]);
        store.put_image(&older).expect("the first image");
        let mut newer = an_image(&store, "app:v2", b"config two", &[(4, 8)]);
        newer.add_ref(ImageRef::parse("app:v1").expect("a reference"));
        older.pulled_at = "2020-01-01T00:00:00+00:00".to_string();
        newer.pulled_at = "2030-01-01T00:00:00+00:00".to_string();
        store.put_image(&newer).expect("the second image");
        assert_eq!(store.resolve_reference(&ImageRef::parse("app:v1").expect("a reference")).expect("resolve"), Some(newer.id));
    }

    #[test]
    fn a_layer_two_images_share_survives_the_deletion_of_one_of_them() {
        let root = scratch("shared-layer");
        let store = ImageStore::new(&root);
        let shared = store.put_blob_bytes(b"a shared base layer").expect("the shared layer");
        let make = |config: &[u8], extra: &[u8], manifest: &[u8]| {
            let config = store.put_blob_bytes(config).expect("a config");
            let extra = store.put_blob_bytes(extra).expect("a layer");
            ImageDocument::new(
                crate::digest::Digest::of_bytes(manifest),
                "application/vnd.oci.image.manifest.v1+json",
                Platform::host(),
                config,
                ImageConfig::default(),
                vec![
                    Layer { digest: shared.clone(), size: 19, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string() },
                    Layer { digest: extra, size: 9, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string() },
                ],
                "docker.io",
            )
        };
        let first = make(b"config one", b"layer one", b"manifest one");
        let second = make(b"config two", b"layer two", b"manifest two");
        store.put_image(&first).expect("the first image");
        store.put_image(&second).expect("the second image");
        assert_eq!(store.list_images().expect("the catalogue").len(), 2);

        store.remove_image(&first.id).expect("the removal");
        assert!(!store.has_image(&first.id));
        let removed = store.garbage_collect().expect("collection");
        // The first image's own config and layer go; the shared layer stays, because the second image
        // still names it — that is the only thing that keeps a shared layer safe to delete.
        let digests: Vec<&Digest> = removed.iter().map(|(digest, _)| digest).collect();
        assert!(digests.contains(&&first.config));
        assert!(digests.contains(&&first.layers[1].digest));
        assert!(!digests.contains(&&shared), "the shared layer was kept");
        assert!(store.has_blob(&shared));
        assert!(store.has_blob(&second.config));

        // Deleting the last image referencing it makes it collectable.
        store.remove_image(&second.id).expect("the removal");
        let removed = store.garbage_collect().expect("collection");
        assert!(removed.iter().any(|(digest, _)| digest == &shared));
        assert_eq!(store.blob_bytes().expect("the bytes"), 0);
        assert_eq!(store.list_images().expect("the catalogue"), Vec::new());
    }

    #[test]
    fn garbage_collection_leaves_a_blob_that_is_not_a_blob_alone_and_reports_what_it_removed() {
        let root = scratch("gc-junk");
        let store = ImageStore::new(&root);
        let image = an_image(&store, "app:v1", b"a config", &[(5, 32)]);
        store.put_image(&image).expect("the image");
        // Something that is not a blob name at all: a stray file. Collection reports it and leaves it,
        // because deleting a file we do not understand is worse than leaving it for the operator.
        std::fs::write(store.blobs_dir().join("not-a-digest"), b"junk").expect("the stray file");
        let removed = store.garbage_collect().expect("collection");
        assert!(removed.is_empty(), "{removed:?}");
        assert!(store.blobs_dir().join("not-a-digest").is_file());
        // The stray file is counted too: the number answers "what does this directory occupy",
        // not "what do the images occupy" — a distinction the operator sees in the disk usage.
        assert_eq!(store.blob_bytes().expect("the bytes"), 32 + 8 + 4);
    }

    #[test]
    fn listing_the_catalogue_is_newest_first_and_skips_a_document_it_cannot_read() {
        let root = scratch("listing");
        let store = ImageStore::new(&root);
        let mut older = an_image(&store, "older:v1", b"config one", &[(6, 8)]);
        older.pulled_at = "2020-01-01T00:00:00+00:00".to_string();
        let mut newer = an_image(&store, "newer:v1", b"config two", &[(7, 8)]);
        newer.pulled_at = "2030-01-01T00:00:00+00:00".to_string();
        store.put_image(&older).expect("the older image");
        store.put_image(&newer).expect("the newer image");
        let listed = store.list_images().expect("the catalogue");
        assert_eq!(listed.iter().map(|image| image.id.clone()).collect::<Vec<_>>(), vec![newer.id.clone(), older.id.clone()]);

        // A document nobody can read is skipped rather than failing the listing; the other images are
        // still listed, and the log carries the reason.
        std::fs::write(store.images_dir().join("broken.yaml"), "id: not a digest\n").expect("the broken document");
        // A document whose id does not match its file name is a mistake, not an image with two names.
        let copied = store.image_path(&older.id).with_file_name("0000000000000000000000000000000000000000000000000000000000000000.yaml");
        std::fs::copy(store.image_path(&older.id), &copied).expect("the copy");
        let listed = store.list_images().expect("the catalogue");
        assert_eq!(listed.len(), 2, "the unreadable documents are skipped, the images are not");
        assert!(listed.iter().any(|image| image.id == newer.id));
    }

    #[test]
    fn a_workspace_wildcard_follows_the_catalogue_and_a_missing_one_finds_nothing() {
        let root = scratch("wildcard");
        let store = ImageStore::new(&root);
        let one = an_image(&store, "ghcr.io/owner/app:v1", b"config one", &[(8, 8)]);
        let two = an_image(&store, "ghcr.io/owner/app:v2", b"config two", &[(9, 8)]);
        let other = an_image(&store, "alpine:3.20", b"config three", &[(10, 8)]);
        for image in [&one, &two, &other] {
            store.put_image(image).expect("the image");
        }
        let mut found = store.images_in_repository("ghcr.io/owner/app").expect("the repository");
        found.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(found.len(), 2);
        assert_eq!(store.images_in_repository("*").expect("everything").len(), 3);
        assert_eq!(store.images_in_repository("nobody/app").expect("nothing").len(), 0);
    }

    #[test]
    fn a_partial_download_left_by_a_previous_run_is_swept_at_start_up() {
        let root = scratch("sweep");
        let store = ImageStore::new(&root);
        std::fs::create_dir_all(store.incoming_dir()).expect("incoming");
        std::fs::write(store.incoming_dir().join("left-behind.part"), b"half a layer").expect("the partial file");
        // `docker load` stages an archive in a **directory** under `incoming/`, so a killed import
        // leaves one; the sweep has to take that too, or a deployment collects them for ever.
        let staged = store.incoming_dir().join("load-left-behind");
        std::fs::create_dir_all(staged.join("blobs/sha256")).expect("the staging directory");
        std::fs::write(staged.join("blobs/sha256/aa"), b"half an archive").expect("a staged file");
        assert_eq!(store.sweep_incoming().expect("the sweep"), 2);
        assert_eq!(store.sweep_incoming().expect("an empty sweep"), 0);
        assert_eq!(std::fs::read_dir(store.incoming_dir()).expect("incoming").count(), 0);
    }
}
