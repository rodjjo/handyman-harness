//! The stage lifecycle's bookkeeping: a stage that has **finished** (the untagged image it committed
//! and the tree that image unpacks to, which a later `COPY --from` walks) and the empty `scratch` base
//! a `FROM scratch` build starts from.
//!
//! Child of the crate root; the stage machine itself is the `Build` in `build`.

use std::path::PathBuf;

use harness_docker_images::archive::OCI_MANIFEST;
use harness_docker_images::{ImageDocument, Platform};

/// A stage that has finished: the untagged image it committed and the tree that image unpacks to.
///
/// A later `FROM <name>` uses the image as its base, and a `COPY --from=<name>` walks its tree — which is
/// why the tree is materialised once, here, rather than while the instruction runs.
pub(crate) struct FinishedStage {
    /// The `AS <name>` the file gave it, when it gave one.
    pub(crate) name: Option<String>,
    /// The image, in the store and **untagged**: an intermediate is nobody's build product (§11.1).
    pub(crate) image: ImageDocument,
    /// Its flattened filesystem, as `COPY --from` reads it.
    pub(crate) tree: PathBuf,
}

/// The document a `FROM scratch` build starts from: **no** image, and no layers.
///
/// It never reaches the store — `unpack_image` over zero layers makes the empty tree the build's lower
/// half, and the commit writes the layers the build did make — so the id is a fixed digest of the word
/// itself rather than anything a registry could hand out.
pub(crate) fn scratch_image() -> ImageDocument {
    ImageDocument::new(
        harness_docker_images::Digest::of_bytes(b"scratch"),
        OCI_MANIFEST,
        Platform::host(),
        harness_docker_images::Digest::of_bytes(b"scratch configuration"),
        harness_docker_images::ImageConfig::default(),
        Vec::new(),
        "scratch",
    )
}
