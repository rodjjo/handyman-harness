//! The supervisor against the real pinned BuildKit — a live test, ignored by default.
//!
//! It needs the release binaries on `PATH` (`buildkitd`, `buildctl`, `buildkit-runc`) and
//! `rootlesskit`, exactly what `./install-system-deps.sh` installs. Run it with the pinned release
//! unpacked under `temp/`:
//!
//! ```text
//! PATH="$PWD/temp/buildkit-v0.33.0/bin:$PATH" \
//!   CARGO_HOME=$PWD/temp/cargo RUSTC=$HOME/.cargo/bin/rustc \
//!   cargo test -p harness-docker-build --test buildkit_live -- --ignored --nocapture
//! ```
//!
//! What it proves is the product path, not a hand-written command line: `RootlessBuildKitSupervisor`
//! starts the daemon, its socket accepts connections, and BuildKit's own client builds a Dockerfile
//! whose `RUN` has to execute inside the rootless worker.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use harness_docker_build::buildkit::RootlessBuildKitSupervisor;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("the repository root")
}

/// A scratch directory of this test's own under the project's `temp/` (never `/tmp`, which the
/// operator's notes say is wiped between commands), with a **short** name because two Unix sockets
/// live below it and an `AF_UNIX` path is capped at 107 bytes.
fn scratch(tag: &str) -> PathBuf {
    let root = repo_root().join("temp").join(format!("bkl{tag}{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a scratch directory");
    root
}

/// The smallest thing that behaves like an image with a shell: dash, its loader and libc.
fn a_context_with_a_shell(context: &Path) {
    std::fs::create_dir_all(context.join("shell")).expect("the context's shell directory");
    for (inside, host) in [
        ("shell/dash", "/bin/dash"),
        ("shell/libc.so.6", "/lib/x86_64-linux-gnu/libc.so.6"),
        ("shell/ld-linux-x86-64.so.2", "/lib64/ld-linux-x86-64.so.2"),
    ] {
        let source = Path::new(host);
        assert!(source.exists(), "{host} is needed to build a runnable image");
        std::fs::copy(source, context.join(inside)).expect("copy the shell into the context");
    }
    std::fs::write(context.join("hello.txt"), "BuildKit inside a workspace\n").expect("the copied file");
    std::fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         COPY shell/dash /bin/sh\n\
         COPY shell/libc.so.6 /lib/x86_64-linux-gnu/libc.so.6\n\
         COPY shell/ld-linux-x86-64.so.2 /lib64/ld-linux-x86-64.so.2\n\
         COPY hello.txt /hello.txt\n\
         RUN echo ran-in-buildkit > /run-marker && test -s /run-marker\n",
    )
    .expect("the Dockerfile");
}

#[test]
#[ignore = "needs rootlesskit and the pinned BuildKit release on PATH (see this file's header)"]
fn a_supervised_workspace_builds_a_dockerfile_with_run() {
    let root = scratch("build");
    let workspace_root = root.join("workspace");
    std::fs::create_dir_all(&workspace_root).expect("the workspace root");
    let context = root.join("context");
    a_context_with_a_shell(&context);

    let supervisor = RootlessBuildKitSupervisor::with_executables(
        root.join("state"),
        "rootlesskit",
        "buildkitd",
    )
    .with_start_timeout(Duration::from_secs(30));
    let endpoint = supervisor.start_workspace(&workspace_root, None).expect("the daemon starts");
    assert!(endpoint.endpoint.starts_with("unix:///"), "{}", endpoint.endpoint);
    assert!(endpoint.socket_path.exists(), "the socket is there");

    let output_path = root.join("result.tar");
    let built = Command::new("buildctl")
        .arg("--addr")
        .arg(&endpoint.endpoint)
        .args(["build", "--frontend", "dockerfile.v0"])
        .arg("--local")
        .arg(format!("context={}", context.display()))
        .arg("--local")
        .arg(format!("dockerfile={}", context.display()))
        .arg("--output")
        .arg(format!("type=oci,dest={}", output_path.display()))
        .output()
        .expect("buildctl runs");
    let log = supervisor
        .stop_workspace(&workspace_root)
        .expect("the daemon stops");
    assert!(log, "a daemon was running");

    assert_eq!(
        built.status.code(),
        Some(0),
        "BuildKit's own client failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr),
    );
    let size = std::fs::metadata(&output_path).expect("the exported OCI archive").len();
    assert!(size > 0, "BuildKit exported a non-empty OCI archive");
    assert!(
        !endpoint.socket_path.exists(),
        "stopping removes the socket so a stale one cannot be connected to"
    );
    assert!(endpoint.state_dir.exists(), "stopping keeps the workspace's cache and state");

    // A stopped workspace starts again: the cache and state are reused, and the socket comes back at
    // the same path (RootlessKit's own state directory was cleared, so it does not refuse to start).
    let restarted = supervisor.start_workspace(&workspace_root, None).expect("the daemon restarts");
    assert_eq!(restarted.socket_path, endpoint.socket_path);
    assert!(restarted.socket_path.exists(), "the socket is back");
    assert!(supervisor.stop_workspace(&workspace_root).expect("the daemon stops again"));

    // The daemon was stopped above, so `remove_workspace` has nothing left to stop: it answers
    // `false` and still takes the workspace's state and cache with it.
    let stopped = supervisor.remove_workspace(&workspace_root).expect("removal");
    assert!(!stopped, "the daemon was already stopped, so removal only removes the state");
    assert!(!endpoint.state_dir.exists(), "removal takes the cache with it");
    let _ = std::fs::remove_dir_all(root);
}

/// An image in the harness's own store, built from the host's shell, so a `FROM` can be served by the
/// store bridge. This is deliberately **not** a registry pull: the whole point of the bridge is that
/// BuildKit resolves the image from `ImageStore`.
fn seed_a_stored_image(store: &harness_docker_images::ImageStore, tag: &str) -> harness_docker_images::ImageDocument {
    use harness_docker_images::{Digest, ImageConfig, ImageDocument, ImageRef, Layer, Platform};

    let mut builder = tar::Builder::new(Vec::new());
    for (inside, host) in [
        ("bin/sh", "/bin/dash"),
        ("lib/x86_64-linux-gnu/libc.so.6", "/lib/x86_64-linux-gnu/libc.so.6"),
        ("lib64/ld-linux-x86-64.so.2", "/lib64/ld-linux-x86-64.so.2"),
    ] {
        let bytes = std::fs::read(host).unwrap_or_else(|err| panic!("read {host}: {err}"));
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_uid(0);
        header.set_gid(0);
        header.set_cksum();
        builder.append_data(&mut header, inside, bytes.as_slice()).expect("a tar entry");
    }
    let layer_bytes = builder.into_inner().expect("the layer tar");
    let layer = store.put_blob_bytes(&layer_bytes).expect("the layer blob");
    let platform = Platform::host();
    let config = serde_json::json!({
        "architecture": platform.architecture,
        "os": "linux",
        "config": { "Cmd": ["/bin/sh"] },
        "rootfs": { "type": "layers", "diff_ids": [layer.to_string()] },
    });
    let config_bytes = serde_json::to_vec(&config).expect("the config JSON");
    let config_digest = store.put_blob_bytes(&config_bytes).expect("the config blob");
    let mut document = ImageDocument::new(
        Digest::of_bytes(format!("stored:{tag}").as_bytes()),
        "application/vnd.oci.image.manifest.v1+json",
        platform,
        config_digest,
        ImageConfig { cmd: vec!["/bin/sh".to_string()], ..ImageConfig::default() },
        vec![Layer {
            digest: layer,
            size: layer_bytes.len() as u64,
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        }],
        "docker.io",
    );
    document.add_ref(ImageRef::parse(tag).expect("a reference"));
    store.put_image(&document).expect("the stored image");
    document
}

#[test]
#[ignore = "needs rootlesskit and the pinned BuildKit release on PATH (see this file's header)"]
fn the_store_bridge_serves_a_from_and_blocks_a_missing_one() {
    use harness_docker_build::buildkit::{BuildKitBridge, RootlessBuildKitSupervisor};
    use harness_docker_images::{AllowList, ImageStore};

    let root = scratch("bridge");
    let workspace_root = root.join("workspace");
    std::fs::create_dir_all(&workspace_root).expect("the workspace root");
    let store = ImageStore::new(root.join("store"));
    seed_a_stored_image(&store, "harness/stored:1");
    let mut allow = AllowList::new();
    allow.add(&store, "harness/stored:1").expect("the allowed image");

    let supervisor = RootlessBuildKitSupervisor::with_executables(root.join("state"), "rootlesskit", "buildkitd")
        .with_launcher(env!("CARGO_BIN_EXE_harness-buildkit-launcher"))
        .with_start_timeout(Duration::from_secs(30));
    let bridge = BuildKitBridge { store, allow, pull_through: false };
    let endpoint = supervisor
        .start_workspace(&workspace_root, Some(&bridge))
        .expect("the bridged daemon starts");
    assert!(endpoint.store_bridge, "the endpoint reports the bridge");

    // `FROM harness/stored:1` is a Docker Hub name to the frontend, and the store's mirror answers it:
    // the image is built for real, with a `RUN` that proves the worker ran.
    let context = root.join("context");
    std::fs::create_dir_all(&context).expect("the context");
    std::fs::write(
        context.join("Dockerfile"),
        "FROM harness/stored:1\nRUN echo served-by-the-store > /marker && test -s /marker\n",
    )
    .expect("the Dockerfile");
    let built = run_buildctl(&endpoint.endpoint, &context, &root.join("from-store.tar"));
    assert_eq!(
        built.status.code(),
        Some(0),
        "a stored image must build:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr),
    );
    assert!(root.join("from-store.tar").exists(), "the OCI archive was written");

    // The same build for an image the store does not hold must **fail**, not fall through to the
    // Internet. The name matters: `alpine` is a real, publicly pullable image, so a build that
    // succeeded here would prove the mirror was a cache and not a boundary. (The test needs the
    // pinned release, so it is ignored by default; on a host with no network this would fail for the
    // other reason, which is why the message is printed.)
    let missing = root.join("missing-context");
    std::fs::create_dir_all(&missing).expect("the missing context");
    std::fs::write(missing.join("Dockerfile"), "FROM alpine:3.20\nRUN true\n").expect("the Dockerfile");
    let refused = run_buildctl(&endpoint.endpoint, &missing, &root.join("missing.tar"));
    assert_ne!(
        refused.status.code(),
        Some(0),
        "a missing image must not be pulled:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr),
    );
    // The reason is worth seeing: "the registry is unreachable" (blocked) and "the store has no
    // answer" are different facts, and the first is what makes this a boundary rather than a cache.
    eprintln!(
        "the missing image was refused with:\n{}",
        String::from_utf8_lossy(&refused.stderr).lines().take(8).collect::<Vec<_>>().join("\n")
    );
    // The exporter opens its destination before solving, so the file may exist; it holds nothing.
    let exported = std::fs::metadata(root.join("missing.tar")).map(|metadata| metadata.len()).unwrap_or(0);
    assert_eq!(exported, 0, "a failed build exported no archive");

    assert!(supervisor.stop_workspace(&workspace_root).expect("the daemon stops"));
    let _ = supervisor.remove_workspace(&workspace_root);
    let _ = std::fs::remove_dir_all(root);
}

/// One `buildctl` build, with the output captured.
fn run_buildctl(endpoint: &str, context: &Path, output: &Path) -> std::process::Output {
    Command::new("buildctl")
        .arg("--addr")
        .arg(endpoint)
        .args(["build", "--frontend", "dockerfile.v0"])
        .arg("--local")
        .arg(format!("context={}", context.display()))
        .arg("--local")
        .arg(format!("dockerfile={}", context.display()))
        .arg("--output")
        .arg(format!("type=oci,dest={}", output.display()))
        .output()
        .expect("buildctl runs")
}
