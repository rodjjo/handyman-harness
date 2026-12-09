//! The container **image store** (`specs/feature-sandboxed-containers.md` §4.1–§4.2).
//!
//! Two things live under one root — by default `<db>/container-images`:
//!
//! * **blobs**, content-addressed: `blobs/sha256/<hex>` is the file whose bytes hash to `<hex>`. A
//!   blob's name *is* its content, so a re-pull of a layer costs nothing, a corrupt blob is caught by
//!   reading it back, and two images that share a layer store it once;
//! * the **catalogue**, one document per image (`images/sha256/<hex>.yaml`), holding what a container
//!   needs from the manifest and config: the platform, the entrypoint and command, the environment,
//!   the user, the exposed ports, the labels, the ordered layer digests and the tags pointing at it.
//!
//! There is deliberately **no database engine** here. The harness persists YAML documents and
//! content-addressed files everywhere else (`harness-database`'s workspace and session files,
//! `harness-qemu`'s media library), and §4.2 argues the same choice for this catalogue: one on-disk
//! style, one backup story, and a store the operator can read by hand. The blobs stay files either
//! way — a multi-hundred-megabyte layer is not a database value — so the catalogue is an index that
//! can be moved behind its own API if it ever outgrows a directory scan.
//!
//! The store knows nothing about containers. It answers "which images exist", "give me this blob",
//! "does this workspace's allow list grant this image" — the lifecycle is `harness-docker-containers`
//! and the surfaces are `harness-docker-admin`.

pub mod allow;
pub mod archive;
pub mod digest;
pub mod image;
pub mod json;
pub mod registries;
pub mod registry;
pub mod registry_server;
pub mod store;

pub use allow::{AllowIssue, AllowList, AllowRule, Resolution};
pub use archive::{export_archive, import_archive, ExportReport, ImportReport, Imported};
pub use digest::Digest;
pub use image::{oci_architecture, parse_oci_config, Healthcheck, ImageConfig, ImageDocument, ImageRef, Layer, Platform};
pub use registries::{Registry, RegistryList};
pub use registry::{PullReport, PushReport, RegistryClient, RegistryCredentials};
pub use registry_server::{RegistryServer, Reply, ReplyBody};
pub use store::ImageStore;

/// A fresh scratch directory for a test.
///
/// The name carries the tag, the process **and the thread**, so two tests that happen to want the same
/// tag cannot delete each other's tree (`cargo test` runs them in parallel, and this helper wipes what
/// it hands out).
#[cfg(test)]
pub(crate) fn scratch(tag: &str) -> std::path::PathBuf {
    harness_docker_testkit::tidy("harness-docker-images-");
    let thread = std::thread::current().id();
    let dir = std::env::temp_dir().join(format!(
        "harness-docker-images-{tag}-{}-{thread:?}",
        std::process::id()
    ));
    // A previous run of the same test (or a killed one) leaves its tree behind; the test wants it empty.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}
