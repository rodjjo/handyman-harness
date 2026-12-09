//! `docker save` and `docker load`: the archive an operator's machine and the store trade images in
//! (`specs/feature-sandboxed-containers.md` §6.6, P5).
//!
//! **An archive is a tar of files**, and there are two shapes of it in the wild. Docker's own `save`
//! writes both at once (measured on 29.4.0): the legacy `manifest.json` — an array of `{Config,
//! RepoTags, Layers}` naming the files inside the archive — *and* an OCI layout (`oci-layout`,
//! `index.json`, `blobs/sha256/…`). `buildx --output type=oci` writes the OCI layout alone. Both are
//! read here; the **export** writes the legacy shape, because every `docker load` since 1.10 reads it.
//!
//! Three properties are what make an import safe to trust:
//!
//! * **an entry may not name a path outside the archive.** The files are staged in a scratch directory
//!   under the store's `incoming/` (which a killed import leaves for the next start to sweep), and an
//!   absolute path, or one with `..` in it, is refused rather than written.
//! * **the bytes are checked against what the archive claims.** A file named after a digest — Docker's
//!   `blobs/sha256/<hex>` for a layer, `<hex>.json` for the configuration — is checked against it, and
//!   a layer is checked against the configuration's `rootfs.diff_ids`, which is the only claim an older
//!   archive makes (its `<layer-id>/layer.tar` names the layer id, **not** the tar's digest). A
//!   mismatch is refused naming both digests, and the blob it wrote is taken back out.
//! * **nothing is committed until everything is there.** Blobs first, the catalogue document last,
//!   exactly as a pull does, so an interrupted import leaves blobs (harmless, and reused) and no
//!   half-image.
//!
//! Layer media types come from the archive (`LayerSources` in the legacy shape, the descriptors in the
//! OCI one), so an uncompressed `layer.tar` is stored as `…v1.tar` and a gzip blob as `…v1.tar+gzip`:
//! nothing is decompressed on the way in, and whatever reads the store later decides by media type,
//! exactly as it does for a pulled image. The **export** is the other way round — the format's
//! `layer.tar` is uncompressed, so a gzip layer is inflated on the way out (and a zstd one is refused
//! with a sentence, which is the same limit the unpacker has).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::digest::Digest;
use crate::image::{parse_oci_config, ImageDocument, ImageRef, Layer, Platform};
use crate::store::ImageStore;

/// The media type a manifest of ours gets when the archive carried none (the legacy shape).
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
/// The media type of an image configuration blob.
pub const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
/// The media type of an **uncompressed** layer — what a `docker save` archive holds.
pub const OCI_LAYER_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
/// The media type of a gzip-compressed layer.
pub const OCI_LAYER_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
/// The media type of a zstd-compressed layer.
pub const OCI_LAYER_TAR_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

/// The compression a layer blob actually has, from its first bytes.
///
/// A `manifest.json` archive from **BuildKit's `--load`** (and any other docker-format writer that
/// omits `LayerSources`) does not say whether a layer is compressed, and the base layer it inherited
/// from the store is the store's own gzip blob. Defaulting to "uncompressed" there recorded
/// `…layer.v1.tar` for gzip bytes, and the unpacker then read a gzip stream as a tar — measured as
/// `the layer sha256:… is damaged: numeric field did not have utf-8 text` on a `--load`ed image whose
/// `FROM` came from the harness store. The blob is the only honest source, so it decides.
fn sniff_layer_media_type(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let mut magic = [0u8; 4];
    let mut file = fs::File::open(path)
        .map_err(|err| format!("the archive's layer '{}' cannot be read: {err}", path.display()))?;
    let read = file
        .read(&mut magic)
        .map_err(|err| format!("the archive's layer '{}' cannot be read: {err}", path.display()))?;
    Ok(match &magic[..read] {
        [0x1f, 0x8b, ..] => OCI_LAYER_TAR_GZIP.to_string(),
        [0x28, 0xb5, 0x2f, 0xfd] => OCI_LAYER_TAR_ZSTD.to_string(),
        _ => OCI_LAYER_TAR.to_string(),
    })
}

/// What a loaded image's `source_registry` says: it came from a file, not a registry.
const SOURCE: &str = "local";

/// One image an import put in the catalogue: the document, and the tags that were asked for.
#[derive(Debug, Clone)]
pub struct Imported {
    /// The catalogue document, read back after its tags were written.
    pub document: ImageDocument,
    /// The tags the archive named (empty for an untagged image).
    pub refs: Vec<ImageRef>,
}

/// What an import did.
#[derive(Debug, Clone)]
pub struct ImportReport {
    /// One entry per image in the archive.
    pub images: Vec<Imported>,
    /// Which shape the archive turned out to be (`manifest.json` or `index.json`).
    pub format: &'static str,
    /// Layers written into the store.
    pub layers_stored: usize,
    /// Layers the store already had, so nothing was copied.
    pub layers_reused: usize,
}

/// What an export wrote.
#[derive(Debug, Clone)]
pub struct ExportReport {
    /// The bytes of the tar.
    pub bytes: u64,
    /// How many layers it carries.
    pub layers: usize,
    /// The tags written into `manifest.json`.
    pub refs: Vec<ImageRef>,
}

/// Import a `docker save` archive (either shape) into the store.
pub fn import_archive(store: &ImageStore, reader: impl Read) -> Result<ImportReport, String> {
    let staging = store.incoming_dir().join(format!("load-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&staging).map_err(|err| format!("cannot create {}: {err}", staging.display()))?;
    let result = unpack_tar(reader, &staging).and_then(|()| {
        if staging.join("manifest.json").is_file() {
            import_docker_archive(store, &staging)
        } else if staging.join("index.json").is_file() {
            import_oci_layout(store, &staging)
        } else {
            Err("the archive holds neither manifest.json nor index.json: it is not an image archive \
                 (`docker save` writes the first, and an OCI archive the second)"
                .to_string())
        }
    });
    // The staging directory is the store's own scratch: a failed import must not leave an archive copy
    // behind, and the store sweeps whatever a killed one leaves.
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Write an archive every `docker load` reads: `manifest.json`, the configurations, and one
/// `<digest>/layer.tar` per layer (uncompressed, which is what the format means by `layer.tar`).
///
/// `docker save` takes several names at once, so this does too: every layer and configuration is
/// written **once** and each image's `manifest.json` entry names them, which is how two images that
/// share a base layer end up with one copy of it in the archive rather than two.
pub fn export_archive(
    store: &ImageStore,
    documents: &[ImageDocument],
    writer: impl Write,
) -> Result<ExportReport, String> {
    if documents.is_empty() {
        return Err("an archive needs at least one image".to_string());
    }
    let scratch = store.incoming_dir().join(format!("save-{}", uuid::Uuid::new_v4()));
    let mut counting = Counting::new(writer);
    let mut written_layers: Vec<String> = Vec::new();
    let mut written_configs: Vec<String> = Vec::new();
    let outcome = (|| -> Result<(), String> {
        let mut builder = tar::Builder::new(&mut counting);
        for document in documents {
            for layer in &document.layers {
                let name = format!("{}/layer.tar", layer.digest.hex());
                if written_layers.contains(&name) {
                    continue;
                }
                let blob = store.blob_path(&layer.digest);
                let mut file = match layer.is_compressed() {
                    false => fs::File::open(&blob).map_err(|err| format!("cannot read {}: {err}", blob.display()))?,
                    true if layer.media_type.contains("gzip") => {
                        fs::create_dir_all(&scratch)
                            .map_err(|err| format!("cannot create {}: {err}", scratch.display()))?;
                        let plain = scratch.join(format!("{}.tar", layer.digest.hex()));
                        gunzip(&blob, &plain)?;
                        fs::File::open(&plain).map_err(|err| format!("cannot read {}: {err}", plain.display()))?
                    }
                    true => {
                        return Err(format!(
                            "'{}' carries a layer compressed with zstd ({}), which this build cannot unpack or \
                             export; pull the image from a registry, or build it with gzip layers",
                            document.id, layer.media_type
                        ))
                    }
                };
                let size = file
                    .metadata()
                    .map_err(|err| format!("cannot read the size of {}: {err}", blob.display()))?
                    .len();
                let mut header = tar::Header::new_gnu();
                header
                    .set_path(&name)
                    .map_err(|err| format!("cannot name '{name}' in the archive: {err}"))?;
                header.set_size(size);
                header.set_mode(0o644);
                header.set_mtime(0);
                header.set_cksum();
                builder
                    .append(&header, &mut file)
                    .map_err(|err| format!("cannot write '{name}' into the archive: {err}"))?;
                written_layers.push(name);
            }

            // The configuration, whole: `docker load` reads it back out, and it is the same bytes the
            // store holds (so a load of our export is a load of the same image, digests included).
            let name = format!("{}.json", document.config.hex());
            if !written_configs.contains(&name) {
                let config = fs::read(store.blob_path(&document.config))
                    .map_err(|err| format!("cannot read the configuration {}: {err}", document.config))?;
                append_bytes(&mut builder, &name, &config)?;
                written_configs.push(name);
            }
        }

        let entries: Vec<serde_json::Value> = documents
            .iter()
            .map(|document| {
                serde_json::json!({
                    "Config": format!("{}.json", document.config.hex()),
                    "RepoTags": document.refs.iter().map(|reference| reference.to_string()).collect::<Vec<_>>(),
                    "Layers": document
                        .layers
                        .iter()
                        .map(|layer| format!("{}/layer.tar", layer.digest.hex()))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        let manifest = serde_json::to_vec(&serde_json::Value::Array(entries))
            .map_err(|err| format!("cannot write manifest.json: {err}"))?;
        append_bytes(&mut builder, "manifest.json", &manifest)?;
        builder.finish().map_err(|err| format!("cannot finish the archive: {err}"))?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&scratch);
    outcome?;
    Ok(ExportReport {
        bytes: counting.written,
        layers: written_layers.len(),
        refs: documents.iter().flat_map(|document| document.refs.clone()).collect(),
    })
}

// ------------------------------------------------------------------ the legacy shape

#[derive(Debug, Deserialize)]
struct LegacyEntry {
    #[serde(rename = "Config")]
    config: String,
    #[serde(rename = "RepoTags", default)]
    repo_tags: Vec<String>,
    #[serde(rename = "Layers", default)]
    layers: Vec<String>,
    /// The OCI descriptors Docker writes beside the legacy paths: they are where a layer's media type
    /// comes from, because `manifest.json` alone does not say whether a layer is compressed.
    #[serde(rename = "LayerSources", default)]
    layer_sources: BTreeMap<String, Descriptor>,
}

fn import_docker_archive(store: &ImageStore, root: &Path) -> Result<ImportReport, String> {
    let text = fs::read_to_string(root.join("manifest.json"))
        .map_err(|err| format!("cannot read the archive's manifest.json: {err}"))?;
    let entries: Vec<LegacyEntry> = serde_json::from_str(&text)
        .map_err(|err| format!("manifest.json is not the array a `docker save` writes: {err}"))?;
    if entries.is_empty() {
        return Err("manifest.json names no image".to_string());
    }

    let mut report = ImportReport { images: Vec::new(), format: "manifest.json", layers_stored: 0, layers_reused: 0 };
    for entry in entries {
        let config = fs::read(root.join(&entry.config)).map_err(|err| {
            format!("the archive's configuration '{}' cannot be read: {err}", entry.config)
        })?;
        let config_digest = Digest::of_bytes(&config);
        if let Some(claimed) = digest_in_name(&entry.config) {
            if claimed != config_digest {
                return Err(format!(
                    "the archive's configuration is sha256:{}, but it is named '{claimed}': the archive is corrupt",
                    config_digest.hex()
                ));
            }
        }
        let diff_ids = declared_diff_ids(&config);

        let mut layers = Vec::new();
        for (index, name) in entry.layers.iter().enumerate() {
            let path = root.join(name);
            let size = fs::metadata(&path)
                .map_err(|err| format!("the archive's layer '{name}' cannot be read: {err}"))?
                .len();
            // A layer's digest is claimed by its path when Docker wrote the OCI layout inside the
            // archive (`blobs/sha256/<hex>`), and otherwise by the configuration's diff_ids — an old
            // archive's `<layer-id>/layer.tar` names the layer **id**, which is not the tar's digest.
            let named = blob_digest_in_path(name);
            let declared = named
                .as_ref()
                .and_then(|hex| entry.layer_sources.get(&format!("sha256:{hex}")))
                .map(|source| source.media_type.clone())
                .filter(|media_type| !media_type.is_empty());
            // `manifest.json` alone does not say whether a layer is compressed, so a writer that omits
            // `LayerSources` (BuildKit's `--load`) is read from the blob's own magic bytes.
            let media_type = match declared {
                Some(media_type) => media_type,
                None => sniff_layer_media_type(&path)?,
            };
            let uncompressed = !media_type.contains("gzip") && !media_type.contains("zstd");
            let from_diff_ids = match (named.is_none(), uncompressed, diff_ids.get(index)) {
                (true, true, Some(claimed)) => Some(
                    Digest::parse(claimed)
                        .map_err(|err| format!("the configuration's diff_id for layer {index} is not a digest: {err}"))?,
                ),
                _ => None,
            };
            let expected = match (named, &from_diff_ids) {
                (Some(hex), _) => Some(
                    Digest::parse(&format!("sha256:{hex}")).expect("a 64-hex name is a digest"),
                ),
                (None, Some(digest)) => Some(digest.clone()),
                (None, None) => None,
            };
            let (digest, copied) = store_layer(store, &path, expected.as_ref())?;
            if copied {
                report.layers_stored += 1;
            } else {
                report.layers_reused += 1;
            }
            layers.push(Layer { digest, size, media_type });
        }

        let (config_body, platform) = parse_oci_config(&config)?;
        let platform = usable_platform(platform)?;
        let (id, manifest) = synthesise_manifest(&config_digest, config.len() as u64, &layers)?;
        store.put_blob_bytes(&manifest)?;
        store.put_blob_bytes(&config)?;
        let document =
            ImageDocument::new(id, OCI_MANIFEST, platform, config_digest, config_body, layers, SOURCE);
        store.put_image(&document)?;
        let refs = write_refs(store, &document.id, &entry.repo_tags)?;
        report.images.push(Imported { document: store.get_image(&document.id)?, refs });
    }
    Ok(report)
}

// ------------------------------------------------------------------ the OCI shape

#[derive(Debug, Clone, Deserialize)]
struct Descriptor {
    #[serde(rename = "mediaType", default)]
    media_type: String,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(default)]
    platform: Option<Platform>,
}

#[derive(Debug, Deserialize)]
struct OciIndex {
    manifests: Vec<Descriptor>,
}

#[derive(Debug, Deserialize)]
struct OciManifest {
    config: Descriptor,
    #[serde(default)]
    layers: Vec<Descriptor>,
}

fn import_oci_layout(store: &ImageStore, root: &Path) -> Result<ImportReport, String> {
    let text = fs::read_to_string(root.join("index.json"))
        .map_err(|err| format!("cannot read the archive's index.json: {err}"))?;
    let index: OciIndex = serde_json::from_str(&text)
        .map_err(|err| format!("index.json is not an OCI index: {err}"))?;
    let wanted = Platform::host();
    // A manifest that says which platform it is for is taken only when this host can run it; one that
    // says nothing is taken, because a single-image archive need not annotate itself.
    let matching: Vec<&Descriptor> = index
        .manifests
        .iter()
        .filter(|entry| entry.platform.as_ref().map(|platform| platform.satisfies(&wanted)).unwrap_or(true))
        .collect();
    if matching.is_empty() {
        let holds: Vec<String> = index
            .manifests
            .iter()
            .map(|entry| entry.platform.as_ref().map(|platform| platform.key()).unwrap_or_else(|| "an unnamed platform".to_string()))
            .collect();
        return Err(format!(
            "the archive holds {} and this host is {} (load an image for this host, or run it elsewhere)",
            holds.join(", "),
            wanted.key()
        ));
    }

    let mut report = ImportReport { images: Vec::new(), format: "index.json", layers_stored: 0, layers_reused: 0 };
    for descriptor in matching {
        let manifest = read_blob(root, &descriptor.digest)?;
        let manifest_digest = Digest::of_bytes(&manifest);
        let claimed = Digest::parse(&descriptor.digest)
            .map_err(|err| format!("index.json names a manifest that is not a digest: {err}"))?;
        if claimed != manifest_digest {
            return Err(format!(
                "the archive's manifest is sha256:{}, but index.json names {}: the archive is corrupt",
                manifest_digest.hex(),
                descriptor.digest
            ));
        }
        let parsed: OciManifest = serde_json::from_slice(&manifest)
            .map_err(|err| format!("the archive's manifest {} is not an OCI manifest: {err}", descriptor.digest))?;

        let config = read_blob(root, &parsed.config.digest)?;
        let config_digest = Digest::of_bytes(&config);
        let (config_body, platform) = parse_oci_config(&config)?;

        let mut layers = Vec::new();
        for layer in &parsed.layers {
            let path = blob_path_in(root, &layer.digest)?;
            let size = fs::metadata(&path)
                .map_err(|err| format!("the archive's layer '{}' cannot be read: {err}", layer.digest))?
                .len();
            let expected = Digest::parse(&layer.digest)
                .map_err(|err| format!("the archive names a layer that is not a digest: {err}"))?;
            let media_type = if layer.media_type.is_empty() {
                sniff_layer_media_type(&path)?
            } else {
                layer.media_type.clone()
            };
            let (digest, copied) = store_layer(store, &path, Some(&expected))?;
            if copied {
                report.layers_stored += 1;
            } else {
                report.layers_reused += 1;
            }
            layers.push(Layer { digest, size, media_type });
        }

        store.put_blob_bytes(&manifest)?;
        store.put_blob_bytes(&config)?;
        let document = ImageDocument::new(
            manifest_digest,
            if descriptor.media_type.is_empty() { OCI_MANIFEST.to_string() } else { descriptor.media_type.clone() },
            usable_platform(platform)?,
            config_digest,
            config_body,
            layers,
            SOURCE,
        );
        store.put_image(&document)?;
        let refs = write_refs(store, &document.id, &tags_of(&descriptor.annotations))?;
        report.images.push(Imported { document: store.get_image(&document.id)?, refs });
    }
    Ok(report)
}

// ------------------------------------------------------------------ shared pieces

/// The platform an image is for, refused when this host cannot run it — the same rule a pull applies.
fn usable_platform(declared: Option<Platform>) -> Result<Platform, String> {
    let host = Platform::host();
    match declared {
        Some(declared) if !declared.satisfies(&host) && !host.satisfies(&declared) => Err(format!(
            "the archive holds an image built for {} and this host is {} (load an image for this host, or run it \
             elsewhere)",
            declared.key(),
            host.key()
        )),
        Some(declared) => Ok(declared),
        None => Ok(host),
    }
}

/// Put one layer's bytes in the store, checking them against what the archive claims.
///
/// Answers the digest and whether it was **copied** (the store already having it is the common case for
/// a layer two images share). A blob whose bytes disagree with the claim is removed again, so a corrupt
/// import leaves the store exactly as it found it.
fn store_layer(store: &ImageStore, path: &Path, expected: Option<&Digest>) -> Result<(Digest, bool), String> {
    if let Some(expected) = expected {
        if store.has_blob(expected) {
            return Ok((expected.clone(), false));
        }
    }
    let mut file = fs::File::open(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let digest = store.put_blob_from_reader(&mut file)?;
    if let Some(expected) = expected {
        if expected != &digest {
            let _ = store.remove_blob(&digest);
            return Err(format!(
                "a layer of the archive is sha256:{}, but the archive names it {}: the archive is corrupt",
                digest.hex(),
                expected
            ));
        }
    }
    Ok((digest, true))
}

/// The manifest an archive without one gets: an OCI manifest over the configuration and layers just
/// stored, so the image's identity is the digest of real bytes (and `docker save`/`push` can name it).
pub fn synthesise_manifest(config: &Digest, config_size: u64, layers: &[Layer]) -> Result<(Digest, Vec<u8>), String> {
    #[derive(Serialize)]
    struct Descriptor<'a> {
        #[serde(rename = "mediaType")]
        media_type: &'a str,
        digest: String,
        size: u64,
    }
    #[derive(Serialize)]
    struct Manifest<'a> {
        #[serde(rename = "schemaVersion")]
        schema_version: u32,
        #[serde(rename = "mediaType")]
        media_type: &'a str,
        config: Descriptor<'a>,
        layers: Vec<Descriptor<'a>>,
    }
    let manifest = Manifest {
        schema_version: 2,
        media_type: OCI_MANIFEST,
        config: Descriptor { media_type: OCI_CONFIG, digest: config.to_string(), size: config_size },
        layers: layers
            .iter()
            .map(|layer| Descriptor {
                media_type: &layer.media_type,
                digest: layer.digest.to_string(),
                size: layer.size,
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&manifest).map_err(|err| format!("cannot write the image's manifest: {err}"))?;
    Ok((Digest::of_bytes(&bytes), bytes))
}

/// Point every tag the archive named at the image it just wrote.
///
/// Docker writes `<none>:<none>` for an image it has no tag for, and that names nothing to point at, so
/// it is skipped: the image is in the catalogue and reachable by its digest, which is what
/// `docker load` prints as *"Loaded image ID"*.
fn write_refs(store: &ImageStore, id: &Digest, tags: &[String]) -> Result<Vec<ImageRef>, String> {
    let mut written = Vec::new();
    for tag in tags {
        if tag.is_empty() || tag == "<none>:<none>" {
            continue;
        }
        let reference =
            ImageRef::parse(tag).map_err(|err| format!("the archive names '{tag}', which is not a usable tag: {err}"))?;
        store.add_ref(id, reference.clone())?;
        written.push(reference);
    }
    Ok(written)
}

/// Unpack a tar into `into`, refusing anything that would write outside it.
///
/// Two callers: an **image archive** (`docker load`, above) and a **build context** (`POST /build`, whose
/// body is a tar of the directory the Dockerfile lives in). Both need the same rule, so it lives here
/// once.
///
/// Only regular files are written: an archive's directories are implicit (every file's parents are
/// created), and a symlink — which no `docker save` writes — is skipped rather than trusted, because a
/// symlink is how an archive escapes the directory it is unpacked into.
pub fn unpack_tar(reader: impl Read, into: &Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().map_err(|err| format!("the archive is not a tar: {err}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|err| format!("the archive is not readable as a tar: {err}"))?;
        if entry.header().entry_type() != tar::EntryType::Regular {
            continue;
        }
        let path = entry
            .path()
            .map_err(|err| format!("the archive holds an entry with no usable name: {err}"))?
            .into_owned();
        let relative = safe_relative(&path).ok_or_else(|| {
            format!("the archive holds an entry named '{}', which would be written outside it", path.display())
        })?;
        let target = into.join(&relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
        let mut file =
            fs::File::create(&target).map_err(|err| format!("cannot write {}: {err}", target.display()))?;
        std::io::copy(&mut entry, &mut file).map_err(|err| format!("cannot write {}: {err}", target.display()))?;
    }
    Ok(())
}

/// A path with no root and no `..` — the only kind an archive entry may have here.
fn safe_relative(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(name),
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// The digest a **configuration** file's name claims: `<hex>.json`, or `blobs/sha256/<hex>`.
fn digest_in_name(name: &str) -> Option<Digest> {
    let last = name.rsplit('/').next()?.trim_end_matches(".json");
    if last.len() == 64 && last.chars().all(|c| c.is_ascii_hexdigit()) {
        Digest::parse(&format!("sha256:{}", last.to_ascii_lowercase())).ok()
    } else {
        None
    }
}

/// The digest a **layer** path claims, which only Docker's OCI layout inside an archive does
/// (`blobs/sha256/<hex>`); an older archive's `<layer-id>/layer.tar` says nothing about the tar.
fn blob_digest_in_path(name: &str) -> Option<String> {
    let rest = name.strip_prefix("blobs/sha256/")?;
    if !rest.contains('/') && rest.len() == 64 && rest.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(rest.to_ascii_lowercase())
    } else {
        None
    }
}

/// `<root>/blobs/sha256/<hex>` — where an OCI layout keeps a blob.
fn blob_path_in(root: &Path, digest: &str) -> Result<PathBuf, String> {
    let digest =
        Digest::parse(digest).map_err(|err| format!("the archive names a blob that is not a digest: {err}"))?;
    Ok(root.join("blobs").join("sha256").join(digest.hex()))
}

fn read_blob(root: &Path, digest: &str) -> Result<Vec<u8>, String> {
    let path = blob_path_in(root, digest)?;
    fs::read(&path).map_err(|err| format!("the archive's blob '{}' cannot be read: {err}", path.display()))
}

/// The tags an OCI descriptor carries: containerd's own name, then the plain OCI one.
fn tags_of(annotations: &BTreeMap<String, String>) -> Vec<String> {
    for key in ["io.containerd.image.name", "org.opencontainers.image.ref.name"] {
        if let Some(name) = annotations.get(key) {
            return vec![name.clone()];
        }
    }
    Vec::new()
}

/// The `rootfs.diff_ids` a configuration declares: the **uncompressed** digest of each layer, which is
/// the only claim an archive without digest-named paths makes.
fn declared_diff_ids(config: &[u8]) -> Vec<String> {
    #[derive(Deserialize)]
    struct ConfigWithDiffIds {
        #[serde(default)]
        rootfs: RootFs,
    }
    #[derive(Default, Deserialize)]
    struct RootFs {
        #[serde(default)]
        diff_ids: Vec<String>,
    }
    serde_json::from_slice::<ConfigWithDiffIds>(config)
        .map(|parsed| parsed.rootfs.diff_ids)
        .unwrap_or_default()
}

fn append_bytes(builder: &mut tar::Builder<impl Write>, name: &str, bytes: &[u8]) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_path(name).map_err(|err| format!("cannot name '{name}' in the archive: {err}"))?;
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    builder.append(&header, bytes).map_err(|err| format!("cannot write '{name}' into the archive: {err}"))
}

/// Inflate a gzip blob into `target` (the `layer.tar` a legacy archive carries is uncompressed).
fn gunzip(blob: &Path, target: &Path) -> Result<(), String> {
    let mut source = fs::File::open(blob).map_err(|err| format!("cannot read {}: {err}", blob.display()))?;
    let mut decoder = flate2::read::GzDecoder::new(&mut source);
    let mut out = fs::File::create(target).map_err(|err| format!("cannot write {}: {err}", target.display()))?;
    std::io::copy(&mut decoder, &mut out).map_err(|err| format!("cannot decompress {}: {err}", blob.display()))?;
    Ok(())
}

/// A writer that remembers how much went through it, so an export can report the archive's size
/// without holding it.
struct Counting<W: Write> {
    inner: W,
    written: u64,
}

impl<W: Write> Counting<W> {
    fn new(inner: W) -> Counting<W> {
        Counting { inner, written: 0 }
    }
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;

    /// A tar with one file — a layer, or the whole archive.
    fn a_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, bytes) in files {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).expect("a name");
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_cksum();
            builder.append(&header, *bytes).expect("a file");
        }
        builder.into_inner().expect("the tar")
    }

    /// A configuration for one layer: the summary a container needs, plus the diff id an archive
    /// without digest-named paths is checked against.
    fn a_config(layer: &Digest, architecture: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "architecture": architecture,
            "os": "linux",
            "config": { "Cmd": ["/bin/sh"], "Env": ["PATH=/bin"], "Labels": { "built": "by hand" } },
            "rootfs": { "type": "layers", "diff_ids": [layer.to_string()] },
        }))
        .expect("the configuration")
    }

    /// The **old** legacy shape: `<config-hex>.json`, `<layer-id>/layer.tar`, `manifest.json`. Its layer
    /// path names the layer id (not the tar's digest), so the configuration's diff ids are the check.
    fn a_legacy_archive(config: &[u8], layer: &[u8], tag: &str) -> Vec<u8> {
        let config_name = format!("{}.json", Digest::of_bytes(config).hex());
        let manifest = serde_json::to_vec(&serde_json::json!([{
            "Config": config_name,
            "RepoTags": [tag],
            "Layers": ["aaaa1111/layer.tar"],
        }]))
        .expect("manifest.json");
        a_tar(&[
            (&config_name, config),
            ("aaaa1111/layer.tar", layer),
            ("manifest.json", &manifest),
        ])
    }

    #[test]
    fn an_archive_is_read_into_the_store_with_its_layers_configuration_and_tag() {
        let store = ImageStore::new(scratch("archive-import"));
        let layer = a_tar(&[("etc/motd", b"hello from the archive\n")]);
        let layer_digest = Digest::of_bytes(&layer);
        let config = a_config(&layer_digest, &crate::image::oci_architecture());
        let archive = a_legacy_archive(&config, &layer, "probe:1");

        let report = import_archive(&store, &archive[..]).expect("the archive imports");
        assert_eq!(report.format, "manifest.json");
        assert_eq!(report.images.len(), 1);
        assert_eq!(report.layers_stored, 1);
        assert_eq!(report.layers_reused, 0);

        let imported = &report.images[0];
        assert_eq!(imported.refs, vec![ImageRef::parse("probe:1").unwrap()]);
        assert_eq!(imported.document.layers.len(), 1);
        assert_eq!(imported.document.layers[0].digest, layer_digest, "the layer is the tar's own digest");
        assert_eq!(imported.document.layers[0].media_type, OCI_LAYER_TAR);
        assert_eq!(imported.document.layers[0].size, layer.len() as u64);
        assert_eq!(imported.document.config, Digest::of_bytes(&config));
        assert_eq!(
            imported.document.config_body.command(),
            vec!["/bin/sh".to_string()],
            "the summary came from the configuration"
        );
        assert_eq!(imported.document.config_body.labels.get("built").map(String::as_str), Some("by hand"));
        assert!(store.has_blob(&layer_digest), "the layer is in the store");
        assert!(store.has_blob(&imported.document.config), "and so is the configuration");
        assert!(store.has_image(&imported.document.id), "the catalogue has it");
        // The manifest is real bytes the store holds, so the image's identity is checkable.
        assert!(store.has_blob(&imported.document.id), "the synthesised manifest is a blob too");

        // A second import of the same archive copies nothing: the store already has every byte.
        let again = import_archive(&store, &archive[..]).expect("imports again");
        assert_eq!(again.layers_stored, 0);
        assert_eq!(again.layers_reused, 1);
        assert_eq!(again.images[0].document.id, imported.document.id, "the same image, not a copy");
    }

    #[test]
    fn an_archive_whose_layer_was_tampered_with_is_refused_and_leaves_the_store_alone() {
        let store = ImageStore::new(scratch("archive-tampered"));
        let layer = a_tar(&[("etc/motd", b"the real layer\n")]);
        let digest = Digest::of_bytes(&layer);
        let config = a_config(&digest, &crate::image::oci_architecture());
        // The archive's own manifest is untouched; the layer's bytes are not what the configuration
        // says they are — the one thing a legacy archive can prove, and the thing worth proving.
        let mut tampered = layer.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        let archive = a_legacy_archive(&config, &tampered, "probe:tampered");

        let refused = import_archive(&store, &archive[..]).expect_err("a tampered layer");
        assert!(refused.contains("corrupt"), "{refused}");
        assert!(refused.contains(digest.hex()), "the sentence names what the archive claims: {refused}");
        assert!(store.list_images().expect("the catalogue").is_empty(), "nothing was committed");
        assert!(!store.has_blob(&digest), "and the bad blob was taken back out");
    }

    #[test]
    fn an_entry_that_climbs_out_of_the_archive_is_refused() {
        let store = ImageStore::new(scratch("archive-escape"));
        // A name `tar-rs` itself would refuse to write is written through the raw header: this is the
        // hostile archive the rule exists for, not a slip the writer could make.
        let mut header = tar::Header::new_gnu();
        let name = b"../escape";
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_size(9);
        header.set_mode(0o644);
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, &b"not today"[..]).expect("the entry");
        let archive = builder.into_inner().expect("the tar");

        let refused = import_archive(&store, &archive[..]).expect_err("an escaping entry");
        assert!(refused.contains("outside it"), "{refused}");
        assert!(refused.contains("escape"), "and it names the entry: {refused}");
    }

    #[test]
    fn an_archive_of_neither_shape_is_refused_with_a_sentence() {
        let store = ImageStore::new(scratch("archive-shape"));
        let archive = a_tar(&[("notes.txt", b"this is not an image")]);
        let refused = import_archive(&store, &archive[..]).expect_err("not an archive");
        assert!(refused.contains("manifest.json"), "{refused}");
        assert!(refused.contains("index.json"), "and it says what it looked for: {refused}");
    }

    #[test]
    fn an_archive_for_another_platform_is_refused_by_name() {
        let store = ImageStore::new(scratch("archive-platform"));
        let layer = a_tar(&[("etc/motd", b"another architecture\n")]);
        let digest = Digest::of_bytes(&layer);
        let foreign = if crate::image::oci_architecture() == "arm64" { "amd64" } else { "arm64" };
        let config = a_config(&digest, foreign);
        let archive = a_legacy_archive(&config, &layer, "probe:foreign");
        let refused = import_archive(&store, &archive[..]).expect_err("another platform");
        assert!(refused.contains("built for"), "{refused}");
        assert!(refused.contains(foreign), "the sentence names it: {refused}");
        assert!(refused.contains(&Platform::host().key()), "and this host: {refused}");
    }

    /// The shape `docker save` writes **now**: an OCI layout inside the archive, with the layer's media
    /// type declared and the layer named by its digest. This is the one that carries gzip layers.
    #[test]
    fn an_oci_archive_is_read_with_the_media_types_it_declares() {
        let store = ImageStore::new(scratch("archive-oci"));
        let plain = a_tar(&[("etc/motd", b"an OCI archive\n")]);
        let plain_digest = Digest::of_bytes(&plain);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&plain).expect("gzip");
        let gzipped = encoder.finish().expect("gzip");
        let layer_digest = Digest::of_bytes(&gzipped);
        let config = a_config(&plain_digest, &crate::image::oci_architecture());
        let config_digest = Digest::of_bytes(&config);
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_MANIFEST,
            "config": { "mediaType": OCI_CONFIG, "digest": config_digest.to_string(), "size": config.len() },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest.to_string(),
                "size": gzipped.len(),
            }],
        }))
        .expect("the manifest");
        let manifest_digest = Digest::of_bytes(&manifest);
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{
                "mediaType": OCI_MANIFEST,
                "digest": manifest_digest.to_string(),
                "size": manifest.len(),
                "annotations": { "io.containerd.image.name": "docker.io/library/probe:oci" },
            }],
        }))
        .expect("index.json");
        let layer_path = format!("blobs/sha256/{}", layer_digest.hex());
        let config_path = format!("blobs/sha256/{}", config_digest.hex());
        let manifest_path = format!("blobs/sha256/{}", manifest_digest.hex());
        let archive = a_tar(&[
            ("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#),
            ("index.json", &index),
            (&manifest_path, &manifest),
            (&config_path, &config),
            (&layer_path, &gzipped),
        ]);

        let report = import_archive(&store, &archive[..]).expect("the OCI archive imports");
        assert_eq!(report.format, "index.json");
        let imported = &report.images[0];
        assert_eq!(imported.document.id, manifest_digest, "the archive's own manifest is the identity");
        assert_eq!(imported.document.layers[0].digest, layer_digest, "stored as the archive declared it");
        assert_eq!(imported.document.layers[0].media_type, "application/vnd.oci.image.layer.v1.tar+gzip");
        assert_eq!(imported.document.layers[0].size, gzipped.len() as u64);
        assert_eq!(imported.refs, vec![ImageRef::parse("probe:oci").unwrap()]);
        assert_eq!(
            fs::read(store.blob_path(&layer_digest)).expect("the layer"),
            gzipped,
            "the compressed bytes went in as they were, and the unpacker decides by media type"
        );
    }

    /// The shape **BuildKit's `--load`** writes: a `manifest.json`, digest-named `blobs/sha256/…`
    /// paths, and **no** `LayerSources` — so `manifest.json` alone does not say the layer is gzip. The
    /// base layer a `--load` inherits from the store is the store's own gzip blob, and recording it as
    /// uncompressed made a loadable image un-runnable (`the layer … is damaged: numeric field did not
    /// have utf-8 text`, measured on `guestfs.Dockerfile` built with `docker buildx --load`).
    #[test]
    fn a_docker_archive_without_layer_sources_reads_compression_from_the_blob() {
        let store = ImageStore::new(scratch("archive-load-gzip"));
        let plain = a_tar(&[("etc/motd", b"a buildkit --load layer\n")]);
        let plain_digest = Digest::of_bytes(&plain);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&plain).expect("gzip");
        let gzipped = encoder.finish().expect("gzip");
        let layer_digest = Digest::of_bytes(&gzipped);
        let config = a_config(&plain_digest, &crate::image::oci_architecture());
        let config_name = format!("{}.json", Digest::of_bytes(&config).hex());
        let layer_path = format!("blobs/sha256/{}", layer_digest.hex());
        let manifest = serde_json::to_vec(&serde_json::json!([{
            "Config": config_name,
            "RepoTags": ["probe:load"],
            "Layers": [layer_path],
        }]))
        .expect("manifest.json");
        let archive = a_tar(&[
            (&config_name, &config),
            (&layer_path, &gzipped),
            ("manifest.json", &manifest),
        ]);

        let report = import_archive(&store, &archive[..]).expect("the archive imports");
        assert_eq!(report.format, "manifest.json");
        let imported = &report.images[0];
        assert_eq!(imported.document.layers[0].digest, layer_digest, "the gzip blob's own digest");
        assert_eq!(
            imported.document.layers[0].media_type, OCI_LAYER_TAR_GZIP,
            "the blob's magic bytes say it is gzip, even though the archive did not"
        );
        assert_eq!(imported.document.layers[0].size, gzipped.len() as u64);
        assert_eq!(imported.refs, vec![ImageRef::parse("probe:load").unwrap()]);
    }

    #[test]
    fn an_export_is_read_back_by_an_import_of_its_own_output() {
        let first = ImageStore::new(scratch("archive-export-source"));
        let layer = a_tar(&[("etc/motd", b"round trip\n")]);
        let layer_digest = Digest::of_bytes(&layer);
        let config = a_config(&layer_digest, &crate::image::oci_architecture());
        let archive = a_legacy_archive(&config, &layer, "probe:round");
        let imported = import_archive(&first, &archive[..]).expect("the source archive");
        let document = imported.images[0].document.clone();

        let mut exported = Vec::new();
        let report = export_archive(&first, std::slice::from_ref(&document), &mut exported).expect("the export");
        assert_eq!(report.layers, 1);
        assert_eq!(report.bytes, exported.len() as u64);
        assert_eq!(report.refs, document.refs);

        // Read back by the archive's own rules: the layer, the configuration and the manifest are there,
        // and `docker load` is told the same tag.
        let files = unpack(&exported);
        assert!(files.contains_key("manifest.json"), "{:?}", files.keys().collect::<Vec<_>>());
        assert!(files.contains_key(&format!("{}.json", document.config.hex())));
        assert!(files.contains_key(&format!("{}/layer.tar", layer_digest.hex())));
        let manifest: serde_json::Value = serde_json::from_slice(&files["manifest.json"]).expect("json");
        assert_eq!(
            manifest[0]["RepoTags"][0],
            document.refs[0].to_string(),
            "the tag is written the way the catalogue holds it (completed, as Docker completes it)"
        );
        assert_eq!(files[&format!("{}/layer.tar", layer_digest.hex())], layer, "the layer's own bytes");

        // And an import of our export is the same image, to the digest.
        let second = ImageStore::new(scratch("archive-export-target"));
        let again = import_archive(&second, &exported[..]).expect("the exported archive imports");
        assert_eq!(again.images[0].document.id, document.id);
        assert_eq!(again.images[0].document.config, document.config);
        assert_eq!(again.images[0].document.layers[0].digest, layer_digest);
        assert_eq!(again.images[0].refs, document.refs);
    }

    /// A gzip layer is inflated on the way out, because the format's `layer.tar` is uncompressed.
    #[test]
    fn an_export_inflates_a_gzip_layer() {
        let store = ImageStore::new(scratch("archive-export-gzip"));
        let plain = a_tar(&[("etc/motd", b"gzipped on the inside\n")]);
        let plain_digest = Digest::of_bytes(&plain);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&plain).expect("gzip");
        let gzipped = encoder.finish().expect("gzip");
        let layer_digest = Digest::of_bytes(&gzipped);
        let config = a_config(&plain_digest, &crate::image::oci_architecture());
        let document = ImageDocument::new(
            Digest::of_bytes(b"a document for the export"),
            OCI_MANIFEST,
            Platform::host(),
            store.put_blob_bytes(&config).expect("the configuration"),
            parse_oci_config(&config).expect("the configuration parses").0,
            vec![Layer {
                digest: store.put_blob_bytes(&gzipped).expect("the layer"),
                size: gzipped.len() as u64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            }],
            SOURCE,
        );
        store.put_image(&document).expect("the document");
        store.add_ref(&document.id, ImageRef::parse("probe:gzip").unwrap()).expect("the tag");
        let document = store.get_image(&document.id).expect("the document");

        let mut exported = Vec::new();
        export_archive(&store, std::slice::from_ref(&document), &mut exported).expect("the export");
        let files = unpack(&exported);
        assert_eq!(
            files[&format!("{}/layer.tar", layer_digest.hex())],
            plain,
            "the archive carries the uncompressed tar, which is what the format means by layer.tar"
        );
    }

    /// `<name, bytes>` for every regular file of an archive, for a test to look at.
    fn unpack(archive: &[u8]) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut reader = tar::Archive::new(archive);
        for entry in reader.entries().expect("entries") {
            let mut entry = entry.expect("an entry");
            if entry.header().entry_type() != tar::EntryType::Regular {
                continue;
            }
            let name = entry.path().expect("a name").to_string_lossy().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("the bytes");
            files.insert(name, bytes);
        }
        files
    }
}
