//! A **real pull**, from a real registry (`specs/feature-sandboxed-containers.md` §4.1).
//!
//! `#[ignore]`d because no unit test may assume network access, a resolver or TLS:
//!
//! ```text
//! CARGO_HOME=… cargo test -p harness-docker-images -- --ignored
//! ```
//!
//! It exists because a hand-built fixture cannot contain what a real image does. `ubuntu:22.04` carries
//! **`"Entrypoint": null`** — the image has no entrypoint — and that `null` was refused with *"the image
//! configuration is not valid JSON: invalid type: null, expected a sequence at line 1 column 442"*: the
//! error the operator reported from the `image_pull` tool (*"can our harness pull ubuntu 22.04 … without
//! having an error"*). Every fixture in the crate had a list there, which is why only a real pull could
//! find it.

use harness_docker_images::{ImageRef, ImageStore, Platform, RegistryClient};

#[ignore = "needs network access, a resolver and TLS"]
#[tokio::test]
async fn ubuntu_22_04_pulls_from_docker_hub_and_its_configuration_reads() {
    harness_docker_testkit::tidy("harness-docker-live-pull-");
    let dir = std::env::temp_dir().join(format!("harness-docker-live-pull-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = ImageStore::new(&dir);
    let client = RegistryClient::new().expect("a registry client");
    let reference = ImageRef::parse("ubuntu:22.04").expect("a reference");

    let report = client
        .pull(&store, &reference, &Platform::host(), None)
        .await
        .expect("ubuntu:22.04 pulls");
    assert_eq!(report.reference.to_string(), "docker.io/library/ubuntu:22.04");
    assert_eq!(
        report.document.config_body.entrypoint,
        Vec::<String>::new(),
        "ubuntu has no entrypoint, which is the `null` this test exists for"
    );
    assert_eq!(report.document.config_body.cmd, vec!["/bin/bash"], "its own default command still reads");
    assert!(report.stored_blobs + report.reused_blobs > 0, "the layer was stored or already there");
    assert!(report.document.size > 0, "and the image knows its size");
    // The image is one a container can actually be built from: the catalogue holds it and the layers are
    // all there, which is the store's own rule ("an image that exists is an image that can run").
    assert!(store.has_image(&report.document.id));
    assert_eq!(
        store.resolve_selector("ubuntu:22.04").expect("resolve"),
        Some(report.document.id.clone())
    );
    let _ = std::fs::remove_dir_all(&dir);
}
