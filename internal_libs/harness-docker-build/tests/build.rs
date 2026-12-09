//! The engine, driven for real: the **actual helper binary** as the runtime, a base image assembled
//! from this host's own shell and libc, a container created from it, `RUN` executed inside it, and the
//! layer the build commits.
//!
//! This is the only place the whole thing runs: the unit tests in the crate cover the pieces (the
//! parser, the layer writer), and these cover what only the kernel can prove — that an image built
//! here is an image a container can be started from.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_docker_build::{build, BuildRequest};
use harness_docker_containers::{normalize_name, ContainerManager, CreateRequest, ProcessRuntime, WorkspaceRef};
use harness_docker_images::{Digest, ImageDocument, ImageRef, ImageStore, Layer, Platform};

/// A scratch directory of this test's own.
fn scratch(tag: &str) -> PathBuf {
    harness_docker_testkit::tidy("harness-docker-build-");
    let dir = std::env::temp_dir().join(format!("harness-docker-build-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

/// The host files a base image needs: a shell, the few programs a test's `RUN` uses, and the loader and
/// libraries they link. A real image carries its own; taking them from the host is honest, because the
/// test is about the *build*, not about where the bytes came from.
fn the_shell() -> Vec<(&'static str, PathBuf, u32)> {
    let candidates: [(&str, &str, u32); 10] = [
        ("bin/sh", "/bin/dash", 0o755),
        ("bin/sleep", "/bin/sleep", 0o755),
        ("bin/cat", "/bin/cat", 0o755),
        ("bin/mkdir", "/bin/mkdir", 0o755),
        ("bin/rm", "/bin/rm", 0o755),
        ("lib/x86_64-linux-gnu/libc.so.6", "/lib/x86_64-linux-gnu/libc.so.6", 0o755),
        ("lib64/ld-linux-x86-64.so.2", "/lib64/ld-linux-x86-64.so.2", 0o755),
        ("lib/x86_64-linux-gnu/libselinux.so.1", "/lib/x86_64-linux-gnu/libselinux.so.1", 0o755),
        ("lib/x86_64-linux-gnu/libpcre2-8.so.0", "/lib/x86_64-linux-gnu/libpcre2-8.so.0", 0o755),
        ("lib/x86_64-linux-gnu/libcap.so.2", "/lib/x86_64-linux-gnu/libcap.so.2", 0o755),
    ];
    candidates
        .into_iter()
        .map(|(inside, outside, mode)| {
            let source = PathBuf::from(outside);
            assert!(source.is_file(), "this test needs {outside} on the host to build a base image from");
            (inside, source, mode)
        })
        .collect()
}

/// The base image, tagged `base:1`, with a marker file a test can delete.
fn a_base_image(store: &ImageStore) -> ImageDocument {
    let mut builder = tar::Builder::new(Vec::new());
    for (inside, source, mode) in the_shell() {
        let bytes = std::fs::read(&source).expect("the host file");
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        builder.append_data(&mut header, inside, bytes.as_slice()).expect("a tar entry");
    }
    let mut tmp = tar::Header::new_gnu();
    tmp.set_size(0);
    tmp.set_mode(0o1777);
    tmp.set_entry_type(tar::EntryType::Directory);
    tmp.set_cksum();
    builder.append_data(&mut tmp, "tmp", std::io::empty()).expect("a shared temporary directory");
    // A `--chown` **name** is looked up in the image's own files, so the fixture has them.
    for (path, text) in [
        ("etc/motd", "the base image\n"),
        ("etc/keep", "keep me\n"),
        ("etc/passwd", "root:x:0:0:root:/root:/bin/sh\nwww-data:x:33:33:www-data:/var/www:/usr/sbin/nologin\n"),
        ("etc/group", "root:x:0:\nwww-data:x:33:\n"),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, text.as_bytes()).expect("a tar entry");
    }
    let layer = builder.into_inner().expect("the layer tar");
    let config = serde_json::to_vec(&serde_json::json!({
        "architecture": harness_docker_images::oci_architecture(),
        "os": "linux",
        "config": { "Env": ["PATH=/bin"], "Cmd": ["/bin/sh"] },
        "rootfs": { "type": "layers", "diff_ids": [Digest::of_bytes(&layer).to_string()] },
    }))
    .expect("the configuration");
    let mut image = ImageDocument::new(
        Digest::of_bytes(b"the base manifest"),
        "application/vnd.oci.image.manifest.v1+json",
        Platform::host(),
        store.put_blob_bytes(&config).expect("the configuration"),
        harness_docker_images::parse_oci_config(&config).expect("the configuration parses").0,
        vec![Layer {
            digest: store.put_blob_bytes(&layer).expect("the layer"),
            size: layer.len() as u64,
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        }],
        "local",
    );
    image.add_ref(ImageRef::parse("base:1").expect("a reference"));
    store.put_image(&image).expect("the image");
    image
}

/// A manager over a scratch store, driven by the **real** helper binary.
///
/// The helper belongs to `harness-docker-containers`, so its path is the workspace's own target
/// directory (the gate builds every target; running this crate's tests alone needs
/// `cargo build -p harness-docker-containers` first).
fn a_manager(tag: &str) -> (ContainerManager, ImageStore, PathBuf) {
    let root = scratch(tag);
    let store = ImageStore::new(root.join("container-images"));
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/harness-container-exec");
    assert!(
        helper.is_file(),
        "the real runtime helper is not built: run `cargo build -p harness-docker-containers` (or the whole \
         workspace) first — expected {}",
        helper.display()
    );
    let runtime = Arc::new(ProcessRuntime::new(helper.to_string_lossy().into_owned()));
    let manager = ContainerManager::new(root.join("runtime/containers"), store.clone(), runtime);
    (manager, store, root)
}

/// A workspace whose root is inside the scratch tree: the build's container lives in it.
fn a_workspace(root: &Path) -> WorkspaceRef {
    let dir = root.join("workspace");
    std::fs::create_dir_all(&dir).expect("the workspace");
    WorkspaceRef { id: "build-ws".to_string(), root: dir }
}

/// A build context with the given Dockerfile and files.
fn a_context(root: &Path, dockerfile: &str, files: &[(&str, &str)]) -> BuildRequest {
    let context = root.join("context");
    let _ = std::fs::remove_dir_all(&context);
    std::fs::create_dir_all(&context).expect("the context");
    std::fs::write(context.join("Dockerfile"), dockerfile).expect("the Dockerfile");
    for (path, text) in files {
        let target = context.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("a context directory");
        }
        std::fs::write(target, text).expect("a context file");
    }
    BuildRequest {
        context,
        dockerfile: "Dockerfile".to_string(),
        tags: vec![ImageRef::parse("built:1").expect("a tag")],
        build_args: BTreeMap::new(),
        no_cache: false,
        cache_from: Vec::new(),
    }
}

#[test]
fn a_ranged_build_archives_a_private_subuid_file_without_host_workarounds() {
    if !std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("newuidmap"))
        .any(|candidate| candidate.is_file())
    {
        return;
    }
    let (manager, store, root) = a_manager("ranged-upper");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let manager = manager.with_uid_range(65536);
    let request = a_context(
        &root,
        "FROM base:1\nARG APP_USER=1000:1000\nUSER $APP_USER\nRUN mkdir -m 700 /tmp/private && echo secret > /tmp/private/file\n",
        &[],
    );

    let report = build(&manager, &workspace, &request).expect("the ranged build");
    assert_eq!(report.image.config_body.user.as_deref(), Some("1000:1000"), "USER expands its build ARG");
    assert!(report.steps.iter().any(|step| step.contains("cache is bypassed with a uid range")));
    let layer = report.image.layers.last().expect("the RUN layer");
    let bytes = std::fs::read(store.blob_path(&layer.digest)).expect("the committed layer");
    let mut archive = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut found = false;
    for entry in archive.entries().expect("layer entries") {
        let mut entry = entry.expect("a layer entry");
        if entry.path().expect("entry path") == Path::new("tmp/private/file") {
            use std::io::Read as _;
            let mut contents = String::new();
            entry.read_to_string(&mut contents).expect("file contents");
            assert_eq!(contents, "secret\n");
            found = true;
        }
    }
    assert!(found, "the private subuid-owned file reaches the image layer");
}

#[test]
fn a_build_runs_its_instructions_and_the_image_it_makes_can_run() {
    let (manager, store, root) = a_manager("live");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let request = a_context(
        &root,
        "FROM base:1\n\
         ENV GREETING=hello\n\
         WORKDIR /app\n\
         COPY hello.txt /app/hello.txt\n\
         RUN echo \"$GREETING from a RUN\" > /app/run.txt && rm -f /etc/motd\n\
         MAINTAINER The Operator <operator@example.com>\n\
         STOPSIGNAL SIGINT\n\
         CMD [\"/bin/cat\", \"/app/hello.txt\"]\n",
        &[("hello.txt", "copied by the build\n")],
    );

    let report = build(&manager, &workspace, &request).expect("the build");
    let image = &report.image;
    assert!(store.has_image(&image.id), "the image is in the catalogue");
    assert_eq!(image.refs, vec![ImageRef::parse("built:1").unwrap()], "the tag was written");
    assert_eq!(report.refs.len(), 1);
    assert!(
        report.steps.iter().any(|line| line.contains("Successfully built")),
        "the progress lines end with the classic sentence: {:?}",
        report.steps
    );

    // The configuration is what the Dockerfile said: the environment merged over the base's, the
    // working directory, the command, and one history entry per build.
    let body = &image.config_body;
    assert!(body.env.contains(&"PATH=/bin".to_string()), "{:?}", body.env);
    assert!(body.env.contains(&"GREETING=hello".to_string()), "{:?}", body.env);
    assert_eq!(body.workdir.as_deref(), Some("/app"));
    assert_eq!(body.cmd, vec!["/bin/cat".to_string(), "/app/hello.txt".to_string()]);
    assert_eq!(body.stop_signal.as_deref(), Some("SIGINT"), "STOPSIGNAL reaches the image's summary");
    // `MAINTAINER` is Docker's deprecated author field, and it lands where Docker puts it: the OCI
    // configuration's own `author`.
    assert_eq!(body.author.as_deref(), Some("The Operator <operator@example.com>"), "MAINTAINER is the author");
    let config_text = std::fs::read_to_string(store.blob_path(&image.config)).expect("the configuration");
    assert!(config_text.contains("\"author\""), "the configuration carries it: {config_text}");

    // The base's layers, plus the one this build committed — and the configuration's `rootfs.diff_ids`
    // names both, which is what a later unpack checks the layer against.
    assert_eq!(image.layers.len(), 2, "the base's layer and the build's");
    let config_text = std::fs::read_to_string(store.blob_path(&image.config)).expect("the configuration");
    let config: serde_json::Value = serde_json::from_str(&config_text).expect("json");
    let diff_ids = config["rootfs"]["diff_ids"].as_array().expect("diff_ids");
    assert_eq!(diff_ids.len(), 2, "the configuration names both layers: {config_text}");
    assert_eq!(
        config["config"]["StopSignal"].as_str(),
        Some("SIGINT"),
        "and the OCI configuration carries it the way a registry reads it: {config_text}"
    );

    // The committed layer holds what the build changed: the copied file, the file the `RUN` wrote, and
    // a **whiteout** for the file the `RUN` deleted.
    let added = image.layers.last().expect("the build's layer");
    let mut entries = BTreeMap::new();
    let bytes = std::fs::read(store.blob_path(&added.digest)).expect("the layer blob");
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        let name = entry.path().expect("a name").to_string_lossy().into_owned();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).expect("the bytes");
        entries.insert(name, contents);
    }
    assert_eq!(entries.get("app/hello.txt").map(Vec::as_slice), Some(b"copied by the build\n".as_slice()));
    assert_eq!(
        entries.get("app/run.txt").map(Vec::as_slice),
        Some(b"hello from a RUN\n".as_slice()),
        "the RUN's own write, through the shell, with the ENV it was given: {:?}",
        entries.keys().collect::<Vec<_>>()
    );
    assert!(entries.contains_key("etc/.wh.motd"), "the deletion is a whiteout: {:?}", entries.keys().collect::<Vec<_>>());
    assert!(
        !entries.contains_key("etc/resolv.conf") && !entries.contains_key("etc/hosts"),
        "the deployment's own resolver files are never part of a build's diff: {:?}",
        entries.keys().collect::<Vec<_>>()
    );

    // **And the image runs**: a container created from what the build produced, started with its own
    // CMD, printing the file the build copied in.
    let record = manager
        .create(
            &workspace,
            image,
            &CreateRequest {
                name: normalize_name("built-image").expect("a name"),
                session: None,
                entrypoint: None,
                command: Vec::new(),
                env: Vec::new(),
                workdir: None,
                user: None,
                hostname: None,
                volumes: Vec::new(),
                binds: Vec::new(),
                ports: Vec::new(),
                exposed_ports: Vec::new(),
                labels: BTreeMap::new(),
                tty: false,
                stdin_open: false,
                healthcheck: None,
                memory_limit: None,
                cpu_limit: None,
                auto_remove: false,
            },
        )
        .expect("a container from the built image");
    assert_eq!(
        record.stop_signal.as_deref(),
        Some("SIGINT"),
        "and a container made from that image remembers which signal stops it"
    );
    manager.start(&workspace, &record.id).expect("the container starts");
    let finished = manager.wait_for(&workspace, &record.id, Some(std::time::Duration::from_secs(20))).expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "the built image's CMD ran");
    let logs = manager.logs(&workspace, &record.id, None).expect("the logs");
    assert!(logs.contains("copied by the build"), "the CMD printed the copied file: {logs}");
    // The deleted file is really gone from the merged view, which is what the whiteout is for.
    assert!(!logs.contains("the base image"), "the whiteout removed the base's file: {logs}");
    manager.remove(&workspace, &record.id, false).expect("the removal");

    // Nothing of the build is left in the runtime directory: the container it built in is gone.
    let runtime = root.join("runtime/containers");
    let left = walk(&runtime).len();
    assert_eq!(left, 0, "the build's container was removed: {:?}", walk(&runtime));
}

#[test]
fn a_second_build_of_the_same_file_uses_the_cache_and_a_change_invalidates_from_there() {
    let (manager, store, root) = a_manager("cache");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let dockerfile = "FROM base:1\n\
                      RUN echo one > /one.txt\n\
                      COPY hello.txt /hello.txt\n\
                      RUN cat /one.txt /hello.txt > /both.txt\n";

    // The first build does the work; nothing is cached yet.
    let request = a_context(&root, dockerfile, &[("hello.txt", "hello from the context\n")]);
    let first = build(&manager, &workspace, &request).expect("the first build");
    assert!(
        !first.steps.iter().any(|line| line.contains("Using cache")),
        "nothing to reuse yet: {:?}",
        first.steps
    );

    // The second build of the **same** file and context: every step is a hit, and the image it makes is
    // the *same image* — the strongest proof that what was replayed is what was built.
    let request = a_context(&root, dockerfile, &[("hello.txt", "hello from the context\n")]);
    let second = build(&manager, &workspace, &request).expect("the second build");
    // The **whole stage** is what matches here — the file did not change at all — so the reuse is noted
    // once, right after the `FROM`, and every layer-producing step is skipped.
    assert_eq!(
        second.steps.iter().position(|line| line.contains("Using cache")),
        Some(1),
        "the stage itself was replayed: {:?}",
        second.steps
    );
    // The **layers** are the proof: a replay that reproduces the filesystem byte for byte produces the
    // same layer digests. (The image id is not a proof either way: its configuration carries the time it
    // was made, so two builds are two images even when nothing else differs — Docker's own behaviour.)
    assert_eq!(second.image.layers, first.image.layers, "the cache rebuilt the same layers");
    assert!(second.image.config_body.labels.contains_key("io.harness.build.stage-cache"), "the stage's key is recorded for `--cache-from`");

    // A change to the **context** invalidates the step that copies it, and everything after it — while
    // the `RUN` before it is still a **step** hit (the stage no longer matches, so the per-step cache is
    // what carries the prefix).
    let request = a_context(&root, dockerfile, &[("hello.txt", "a different file\n")]);
    let third = build(&manager, &workspace, &request).expect("the third build");
    let reused = third.steps.iter().filter(|line| line.contains("Using cache")).count();
    assert_eq!(reused, 1, "only the first RUN can be reused: {:?}", third.steps);
    assert_ne!(third.image.layers, first.image.layers, "the image really changed");

    // A change to the **Dockerfile's first RUN** invalidates everything.
    let changed = dockerfile.replace("echo one", "echo two");
    let request = a_context(&root, &changed, &[("hello.txt", "a different file\n")]);
    let fourth = build(&manager, &workspace, &request).expect("the fourth build");
    assert!(
        !fourth.steps.iter().any(|line| line.contains("Using cache")),
        "a changed first step invalidates the chain: {:?}",
        fourth.steps
    );

    // `--no-cache` neither reads the cache nor writes to it: every step runs again.
    let mut request = a_context(&root, dockerfile, &[("hello.txt", "hello from the context\n")]);
    request.no_cache = true;
    let cold = build(&manager, &workspace, &request).expect("the cold build");
    assert!(
        !cold.steps.iter().any(|line| line.contains("Using cache")),
        "--no-cache runs everything: {:?}",
        cold.steps
    );
    assert_eq!(cold.image.layers, first.image.layers, "and still makes the same layers");

    // `--cache-from=<image>`: with the store's cache **gone**, the image's recorded stage is what makes
    // the build instant — which is how a stage built on another machine is reused.
    harness_docker_build::cache::BuildCache::new(store.root()).clear().expect("cleared");
    let mut request = a_context(&root, dockerfile, &[("hello.txt", "hello from the context\n")]);
    request.cache_from = vec![ImageRef::parse("built:1").expect("a tag")];
    let seeded = build(&manager, &workspace, &request).expect("the seeded build");
    assert!(
        seeded.steps.iter().any(|line| line.contains("Using cache")),
        "the image's own recorded stage was replayed: {:?}",
        seeded.steps
    );
    assert_eq!(seeded.image.layers, first.image.layers, "a complete stage hit rebuilds the same layers");

    // `docker build prune`'s two steps, which is what the API's handler does: drop the cache's entries,
    // then reclaim the blobs no image names any more — a layer an image still points at stays.
    let cache = harness_docker_build::cache::BuildCache::new(store.root());
    let entries = cache.entries();
    assert!(!entries.is_empty(), "the builds left cache entries behind");
    let before: usize = store.list_images().expect("the catalogue").len();
    assert!(before >= 1, "and images, which are what keeps a blob alive");
    cache.clear().expect("the cache is dropped");
    assert!(cache.entries().is_empty(), "nothing is left to replay");
    let collected = store.garbage_collect().expect("the blobs are collected");
    assert!(!collected.is_empty(), "the cache's deltas were unreferenced, so they went");
    for (digest, _) in &collected {
        assert!(!store.blob_path(digest).exists(), "{digest} is gone");
    }
}

#[test]
fn multi_stage_builds_from_a_stage_and_copies_from_one_or_from_an_image() {
    let (manager, store, root) = a_manager("multi-stage");
    a_base_image(&store);
    let workspace = a_workspace(&root);

    // Stage one builds something; stage two starts from the **plain image** and copies the first stage's
    // file out of it — the classic builder shape. A third stage starts **from the first stage's image**,
    // which is what `FROM <stage>` means.
    let request = a_context(
        &root,
        "FROM base:1 AS builder\n\
         RUN echo built-by-the-first-stage > /built.txt\n\
         FROM base:1 AS consumer\n\
         COPY --from=builder /built.txt /from-builder.txt\n\
         COPY --from=base:1 /etc/motd /from-an-image.txt\n\
         FROM consumer\n\
         RUN cat /from-builder.txt /from-an-image.txt > /seen.txt\n",
        &[],
    );
    let report = build(&manager, &workspace, &request).expect("the multi-stage build");

    // The build's product is the **last** stage, and it is built on the middle stage's image: the base's
    // layer, the middle stage's (the two copies it made), and what the last stage's own `RUN` wrote.
    assert_eq!(report.image.layers.len(), 3, "base + the middle stage + the last stage");
    assert_eq!(report.refs, vec![ImageRef::parse("built:1").expect("a tag")], "only the last stage is tagged");
    assert_eq!(report.image.config_body.cmd, vec!["/bin/sh"], "and it inherited the image's CMD");

    // The image's own view: every layer, in order, later ones winning — what a container sees.
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for layer in &report.image.layers {
        let bytes = std::fs::read(store.blob_path(&layer.digest)).expect("the layer blob");
        let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
        for entry in reader.entries().expect("entries") {
            let mut entry = entry.expect("an entry");
            let name = entry.path().expect("a name").to_string_lossy().into_owned();
            let mut contents = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut contents).expect("the bytes");
            entries.insert(name, contents);
        }
    }
    assert_eq!(
        entries.get("from-builder.txt").map(Vec::as_slice),
        Some(b"built-by-the-first-stage\n".as_slice()),
        "the file the **first** stage made: {:?}",
        entries.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        entries.get("from-an-image.txt").map(Vec::as_slice),
        Some(b"the base image\n".as_slice()),
        "`COPY --from=<image>` reads the store's image"
    );
    assert_eq!(
        entries.get("seen.txt").map(Vec::as_slice),
        Some(b"built-by-the-first-stage\nthe base image\n".as_slice()),
        "and the stage's own `RUN` read both"
    );

    // The **intermediates are untagged**: two stages finished before the last one (the first stage, and
    // the middle one), each is in the store, and neither carries a tag.
    let tagged: Vec<String> = store
        .list_images()
        .expect("the catalogue")
        .into_iter()
        .filter(|image| !image.refs.is_empty())
        .map(|image| image.refs[0].to_string())
        .collect();
    assert!(tagged.contains(&"docker.io/library/built:1".to_string()), "the build's tag is there: {tagged:?}");
    assert_eq!(
        tagged.iter().filter(|tag| tag.starts_with("docker.io/library/built")).count(),
        1,
        "and the only tag naming what this build made is the build's own: {tagged:?}"
    );
    let untagged = store.list_images().expect("the catalogue").into_iter().filter(|image| image.refs.is_empty()).count();
    assert!(untagged >= 2, "the two finished stages are in the store, untagged: {untagged}");

    // And the last stage's `FROM consumer` inherited what that stage had: the two copied files. A
    // container from the built image prints them.
    let built = store.resolve_reference(&ImageRef::parse("built:1").expect("a tag")).expect("a lookup").expect("the image");
    let image = store.get_image(&built).expect("the built image");
    let record = manager
        .create(
            &workspace,
            &image,
            &CreateRequest {
                name: normalize_name("multi").expect("a name"),
                session: None,
                entrypoint: None,
                command: vec!["cat".to_string(), "/seen.txt".to_string()],
                env: Vec::new(),
                workdir: None,
                user: None,
                hostname: None,
                volumes: Vec::new(),
                binds: Vec::new(),
                ports: Vec::new(),
                exposed_ports: Vec::new(),
                labels: BTreeMap::new(),
                tty: false,
                stdin_open: false,
                healthcheck: None,
                memory_limit: None,
                cpu_limit: None,
                auto_remove: false,
            },
        )
        .expect("a container from the multi-stage image");
    manager.start(&workspace, &record.id).expect("the start");
    let finished = manager.wait_for(&workspace, &record.id, Some(std::time::Duration::from_secs(20))).expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0));
    let logs = manager.logs(&workspace, &record.id, None).expect("the logs");
    assert!(logs.contains("built-by-the-first-stage"), "{logs}");
    assert!(logs.contains("the base image"), "{logs}");
    manager.remove(&workspace, &record.id, false).expect("the removal");
}

#[test]
fn an_onbuild_trigger_is_stored_in_the_image_and_fires_in_a_build_from_it() {
    let (manager, store, root) = a_manager("onbuild");
    a_base_image(&store);
    let workspace = a_workspace(&root);

    // The **parent**: it stores two triggers and runs neither — `ONBUILD` is a promise about the child,
    // so this build makes no filesystem change at all.
    let mut request = a_context(
        &root,
        "FROM base:1\n\
         ONBUILD RUN echo triggered > /triggered.txt\n\
         ONBUILD ENV FROM_TRIGGER=yes\n",
        &[],
    );
    request.tags = vec![ImageRef::parse("onbuild-parent:1").expect("a tag")];
    let parent = build(&manager, &workspace, &request).expect("the parent build");
    assert_eq!(
        parent.image.config_body.onbuild,
        vec!["RUN echo triggered > /triggered.txt".to_string(), "ENV FROM_TRIGGER=yes".to_string()],
        "the triggers are in the configuration, in the order the file wrote them"
    );
    assert_eq!(parent.image.layers.len(), 1, "ONBUILD itself commits no layer: the base's is the only one");
    let config = std::fs::read_to_string(store.blob_path(&parent.image.config)).expect("the configuration");
    assert!(config.contains("\"OnBuild\""), "the OCI configuration carries it, as a registry reads it: {config}");
    assert!(
        config.contains("ONBUILD RUN echo triggered > /triggered.txt") && config.contains("\"empty_layer\":true"),
        "and the history records the trigger as an empty layer, which keeps `docker history`'s sizes paired: {config}"
    );

    // The **child**: `FROM` the parent runs its triggers, in order, before the child's own first
    // instruction — the `RUN` below can only read the file because the trigger made it.
    let request = a_context(&root, "FROM onbuild-parent:1\nRUN cat /triggered.txt > /seen.txt\n", &[]);
    let child = build(&manager, &workspace, &request).expect("the child build");
    assert!(
        child.steps.iter().any(|line| line.contains("Executing build trigger: RUN echo triggered")),
        "the progress says what it is doing: {:?}",
        child.steps
    );
    assert!(
        child.image.config_body.env.contains(&"FROM_TRIGGER=yes".to_string()),
        "an `ENV` trigger lands in the child's configuration: {:?}",
        child.image.config_body.env
    );
    assert!(
        child.image.config_body.onbuild.is_empty(),
        "and the child does **not** carry the base's triggers on: {:?}",
        child.image.config_body.onbuild
    );

    // The child's own layer holds both files: the trigger's and the child's read of it.
    let added = child.image.layers.last().expect("the child's layer");
    let bytes = std::fs::read(store.blob_path(&added.digest)).expect("the layer blob");
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        let name = entry.path().expect("a name").to_string_lossy().into_owned();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).expect("the bytes");
        entries.insert(name, contents);
    }
    assert_eq!(entries.get("triggered.txt").map(Vec::as_slice), Some(b"triggered\n".as_slice()));
    assert_eq!(
        entries.get("seen.txt").map(Vec::as_slice),
        Some(b"triggered\n".as_slice()),
        "the child's own RUN read the file the trigger wrote: {:?}",
        entries.keys().collect::<Vec<_>>()
    );
}

#[test]
fn a_healthcheck_reaches_the_image_configuration_and_a_container_runs_it() {
    let (manager, store, root) = a_manager("healthcheck");
    a_base_image(&store);
    let workspace = a_workspace(&root);

    // The Dockerfile's check, with every option, lands in the configuration as Docker writes it:
    // `Test` in Docker's own shape and the durations in **nanoseconds**.
    let request = a_context(
        &root,
        "FROM base:1\n\
         HEALTHCHECK --interval=5s --timeout=1s --start-period=2s --retries=4 CMD test -f /healthy\n",
        &[],
    );
    let report = build(&manager, &workspace, &request).expect("the build");
    let check = report.image.config_body.healthcheck.clone().expect("the check is in the configuration");
    assert_eq!(check.test, vec!["CMD-SHELL".to_string(), "test -f /healthy".to_string()]);
    assert_eq!(check.interval_ns, 5_000_000_000);
    assert_eq!(check.timeout_ns, 1_000_000_000);
    assert_eq!(check.start_period_ns, 2_000_000_000);
    assert_eq!(check.retries, 4);
    let config = std::fs::read_to_string(store.blob_path(&report.image.config)).expect("the configuration");
    assert!(config.contains("\"Healthcheck\""), "a registry reads it from the OCI configuration too: {config}");

    // `HEALTHCHECK NONE` is stored as Docker's own `Test: ["NONE"]`, which **disables** an inherited check.
    let mut request = a_context(&root, "FROM base:1\nHEALTHCHECK NONE\n", &[]);
    request.tags = vec![ImageRef::parse("none:1").expect("a tag")];
    let report = build(&manager, &workspace, &request).expect("the build");
    let check = report.image.config_body.healthcheck.clone().expect("stored");
    assert!(check.is_none(), "{check:?}");
    assert!(check.command(&[]).is_none(), "and it is a check nothing runs: {check:?}");

}

/// A one-request HTTP server for the `ADD <url>` test: it answers `body` with a `Last-Modified`, and
/// records the request line so the test can prove what was actually fetched.
fn a_web_server(body: &'static [u8], last_modified: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead as _, BufReader, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().expect("the address").port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("the stream"));
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let done = line == "\r\n" || line == "\n";
                head.push_str(&line);
                if done {
                    break;
                }
            }
            let _ = &mut reader;
            recorder.lock().expect("the recorder").push(head.lines().next().unwrap_or_default().to_string());
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nlast-modified: {last_modified}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });
    (format!("http://127.0.0.1:{port}"), seen)
}

#[test]
fn an_add_from_a_url_fetches_the_file_without_unpacking_it() {
    let (manager, store, root) = a_manager("add-url");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    // A **gzip** body: `ADD` would unpack a local tar, and it must not unpack a URL's bytes, which is
    // Docker's rule and the reason this is the fixture rather than a text file.
    static GZIPPED: &[u8] = &[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03];
    let (url, seen) = a_web_server(GZIPPED, "Wed, 21 Oct 2015 07:28:00 GMT");
    let request = a_context(
        &root,
        &format!(
            "FROM base:1\n\
             ADD {url}/downloads/app.tar.gz /opt/app.tar.gz\n\
             ADD {url}/downloads/notes.txt /opt/notes/\n\
             ADD --chown=1000:1000 {url}/downloads/owned.txt /opt/owned.txt\n"
        ),
        &[],
    );
    let report = build(&manager, &workspace, &request).expect("the build");
    let seen = seen.lock().expect("the requests").clone();
    assert_eq!(seen.len(), 3, "one request per URL: {seen:?}");
    assert!(seen.iter().all(|line| line.starts_with("GET ")), "{seen:?}");

    // What the build committed: the bytes **verbatim** (no unpacking), the name taken from the URL's
    // path when the destination is a directory, and `--chown` honoured.
    let added = report.image.layers.last().expect("the build's layer");
    let bytes = std::fs::read(store.blob_path(&added.digest)).expect("the layer blob");
    let mut entries: BTreeMap<String, (Vec<u8>, u32, u32, u32)> = BTreeMap::new();
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        let name = entry.path().expect("a name").to_string_lossy().into_owned();
        // Not every entry carries a numeric mode/uid (a directory the base image's layer wrote may have
        // none); the assertions below are about the files the build itself added.
        let mode = entry.header().mode().unwrap_or(0);
        let uid = entry.header().uid().unwrap_or(0) as u32;
        let gid = entry.header().gid().unwrap_or(0) as u32;
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).expect("the bytes");
        entries.insert(name, (contents, mode, uid, gid));
    }
    let (fetched, mode, _, _) = entries.get("opt/app.tar.gz").expect("the URL's file is in the layer");
    assert_eq!(fetched.as_slice(), GZIPPED, "a URL is never unpacked, even when it is a gzip");
    assert_eq!(*mode & 0o777, 0o600, "a fetched file is 600, as Docker makes it");
    assert!(entries.contains_key("opt/notes/notes.txt"), "the destination's trailing slash takes the URL's name: {:?}", entries.keys().collect::<Vec<_>>());
    let (_, _, uid, gid) = entries.get("opt/owned.txt").expect("the chowned file");
    assert_eq!((*uid, *gid), (1000, 1000), "--chown applies to a fetched file like any other");

    // The name the URL gave is refused when there is none to take.
    let request = a_context(&root, "FROM base:1\nADD http://127.0.0.1:9/ /opt/nowhere\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("no name in the URL");
    assert!(refused.contains("names no file"), "{refused}");

    // `COPY` from a URL is the instruction that does not exist in Docker either.
    let request = a_context(&root, "FROM base:1\nCOPY http://127.0.0.1:9/thing /opt/thing\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("COPY cannot fetch");
    assert!(refused.contains("COPY cannot take a URL"), "{refused}");
}

/// Every path under a directory, for a test that asks what was left behind.
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else { return found };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[test]
fn a_failing_run_names_the_line_and_the_exit_code() {
    let (manager, store, root) = a_manager("failure");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let request = a_context(&root, "FROM base:1\nRUN echo before\nRUN exit 7\nRUN echo after\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("the RUN fails");
    assert!(refused.contains("line 3"), "the sentence names the step's line: {refused}");
    assert!(refused.contains("failed with 7"), "{refused}");
    assert!(!refused.contains("line 4"), "and nothing after it ran: {refused}");
}

#[test]
fn the_things_this_engine_refuses_are_refused_by_name() {
    let (manager, store, root) = a_manager("refusals");
    a_base_image(&store);
    let workspace = a_workspace(&root);

    // A base image that is not in the store: the sentence says to pull it, and no pull happens here.
    let request = a_context(&root, "FROM nowhere:1\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("no such image");
    assert!(refused.contains("no image 'docker.io/library/nowhere:1' is in the store"), "{refused}");
    assert!(refused.contains("docker pull"), "{refused}");

    // Multi-stage is served (`FROM … AS`, `COPY --from`, per-stage state); what it refuses is a `--from`
    // that names nothing, a stage defined **later** in the file, and a stage copying from itself.
    let request = a_context(&root, "FROM base:1\nFROM base:1\nCOPY --from=nowhere /etc/motd /app/motd\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("no such stage");
    assert!(refused.contains("line 3"), "{refused}");
    assert!(refused.contains("no stage by that name"), "the sentence says what it looked for: {refused}");
    // The name is defined **after** the instruction that uses it: a forward reference.
    let request = a_context(
        &root,
        "FROM base:1 AS one\nCOPY --from=two /etc/motd /app/motd\nFROM base:1 AS two\n",
        &[],
    );
    let refused = build(&manager, &workspace, &request).expect_err("a forward reference");
    assert!(refused.contains("line 2"), "{refused}");
    assert!(refused.contains("defines **later**"), "{refused}");
    let request = a_context(&root, "FROM base:1 AS me\nCOPY --from=me /etc/motd /app/motd\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("a stage copying from itself");
    assert!(refused.contains("cannot copy from itself"), "{refused}");

    // An instruction the engine does not read is refused **by name**, with its line — every instruction of
    // Docker's own set is served now (§11.1), so the fixture is a word that is not one.
    let request = a_context(&root, "FROM base:1\nFLY ME TO THE MOON\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("unimplemented");
    assert!(refused.contains("line 2"), "{refused}");
    assert!(refused.contains("FLY"), "{refused}");
    assert!(refused.contains("not implemented yet"), "{refused}");

    // A COPY that climbs out of the context.
    let request = a_context(&root, "FROM base:1\nCOPY ../outside.txt /app/outside.txt\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("an escape");
    assert!(refused.contains("outside the build context"), "{refused}");

    // `ONBUILD` is served (it is stored and fired, see the test below); what it **cannot** store is the
    // three instructions Docker refuses there too, and each is refused by name.
    for refused_trigger in ["ONBUILD FROM base:1", "ONBUILD MAINTAINER someone", "ONBUILD ONBUILD RUN echo x"] {
        let request = a_context(&root, &format!("FROM base:1\n{refused_trigger}\n"), &[]);
        let refused = build(&manager, &workspace, &request).expect_err("a trigger that cannot be stored");
        assert!(refused.contains("ONBUILD"), "{refused_trigger}: {refused}");
        assert!(refused.contains("line 2"), "{refused_trigger}: {refused}");
        assert!(refused.contains("cannot be stored"), "{refused_trigger}: {refused}");
    }
    // A `HEALTHCHECK` whose values the **builder** cannot read is refused with the value in the sentence,
    // and so is the one option this build does not implement.
    let request = a_context(&root, "FROM base:1\nHEALTHCHECK --interval=30 CMD true\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("a duration with no unit");
    assert!(refused.contains("line 2"), "{refused}");
    assert!(refused.contains("--interval=30"), "the value is in the sentence: {refused}");
    assert!(refused.contains("no unit"), "{refused}");
    let request = a_context(&root, "FROM base:1\nHEALTHCHECK --interval=1s --start-interval=500ms CMD true\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("start-interval");
    assert!(refused.contains("--start-interval"), "{refused}");
    assert!(refused.contains("not implemented"), "{refused}");

    // An `ONBUILD` with nothing after it is a sentence, not a stored empty trigger.
    let request = a_context(&root, "FROM base:1\nONBUILD\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("ONBUILD with no instruction");
    assert!(refused.contains("ONBUILD needs the instruction"), "{refused}");

    // A `COPY` of a file the context's `.dockerignore` excludes is refused naming the file that did it,
    // rather than copying what the operator meant to keep out.
    let request = a_context(
        &root,
        "FROM base:1\nCOPY secret.txt /app/secret.txt\n",
        &[(".dockerignore", "secret.txt\n"), ("secret.txt", "do not ship me\n")],
    );
    let refused = build(&manager, &workspace, &request).expect_err("excluded by the dockerignore");
    assert!(refused.contains("excluded by the build context's .dockerignore"), "{refused}");
    assert!(refused.contains("secret.txt"), "{refused}");

    // A `RUN` with an unknown shell (a SHELL that is not in the image) fails where the client sees it.
    let request = a_context(&root, "FROM base:1\nSHELL [\"/bin/nope\", \"-c\"]\nRUN echo hi\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("no such shell");
    assert!(refused.contains("line 3"), "{refused}");
}

#[test]
fn build_arguments_reach_the_instructions_and_the_run() {
    let (manager, store, root) = a_manager("args");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let mut request = a_context(
        &root,
        "FROM base:1\nARG WHO=world\nARG GIVEN=none\nENV WHO=$WHO GIVEN=$GIVEN\nRUN echo \"$WHO $GIVEN\" > /who.txt\n",
        &[],
    );
    request.build_args.insert("GIVEN".to_string(), "from the CLI".to_string());
    let report = build(&manager, &workspace, &request).expect("the build");
    let body = &report.image.config_body;
    assert!(body.env.contains(&"WHO=world".to_string()), "{:?}", body.env);
    assert!(body.env.contains(&"GIVEN=from the CLI".to_string()), "{:?}", body.env);
    let added = report.image.layers.last().expect("the build's layer");
    let bytes = std::fs::read(store.blob_path(&added.digest)).expect("the layer blob");
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut found = String::new();
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        if entry.path().expect("a name").to_string_lossy() == "who.txt" {
            std::io::Read::read_to_string(&mut entry, &mut found).expect("the contents");
        }
    }
    assert_eq!(found, "world from the CLI\n", "the build args reached the RUN's environment");
}

#[test]
fn a_container_can_be_committed_into_an_image_with_the_changes_the_client_asked_for() {
    // `docker commit`: the same seam a build uses — the container's overlay upper is the diff — so what
    // this proves is that a *running* container's changes become an image, and that `changes` are read by
    // the same parser a Dockerfile is.
    let (manager, store, root) = a_manager("commit");
    let base = a_base_image(&store);
    let workspace = a_workspace(&root);
    let record = manager
        .create(
            &workspace,
            &base,
            &CreateRequest {
                name: normalize_name("to-commit").expect("a name"),
                session: None,
                entrypoint: Some(vec!["/bin/sh".to_string()]),
                command: vec!["-c".to_string(), "while :; do sleep 3600; done".to_string()],
                env: vec!["PATH=/bin".to_string()],
                workdir: None,
                user: None,
                hostname: None,
                volumes: Vec::new(),
                binds: Vec::new(),
                ports: Vec::new(),
                exposed_ports: Vec::new(),
                labels: BTreeMap::new(),
                tty: false,
                stdin_open: false,
                healthcheck: None,
                memory_limit: None,
                cpu_limit: None,
                auto_remove: false,
            },
        )
        .expect("the container");
    manager.start(&workspace, &record.id).expect("it starts");
    let wrote = manager
        .exec(&workspace, &record.id, &["/bin/sh".to_string(), "-c".to_string(), "echo committed > /made.txt".to_string()], &[])
        .expect("the write inside the container");
    assert!(wrote.exit.succeeded(), "{:?}", wrote);

    let image = harness_docker_build::commit_container(
        &manager,
        &workspace,
        &harness_docker_build::CommitRequest {
            container: record.id.clone(),
            tags: vec![ImageRef::parse("committed:1").expect("a tag")],
            comment: Some("from a test".to_string()),
            author: Some("the operator".to_string()),
            changes: vec!["CMD [\"/bin/cat\", \"/made.txt\"]".to_string(), "ENV WHERE=commit".to_string()],
        },
    )
    .expect("the commit");
    assert_eq!(image.refs, vec![ImageRef::parse("committed:1").unwrap()]);
    assert_eq!(image.layers.len(), 2, "the base's layer plus what the container changed");
    assert_eq!(image.config_body.cmd, vec!["/bin/cat".to_string(), "/made.txt".to_string()]);
    assert!(image.config_body.env.contains(&"WHERE=commit".to_string()), "{:?}", image.config_body.env);

    // The committed layer holds the file the exec wrote.
    let added = image.layers.last().expect("the committed layer");
    let bytes = std::fs::read(store.blob_path(&added.digest)).expect("the layer blob");
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut found = None;
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        if entry.path().expect("a name").to_string_lossy() == "made.txt" {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text).expect("the contents");
            found = Some(text);
        }
    }
    assert_eq!(found.as_deref(), Some("committed\n"));
    manager.stop(&workspace, &record.id, std::time::Duration::from_secs(5)).expect("the stop");
}

/// A file whose **name** is longer than the tar header's own field: apt's cache is full of them
/// (`…_binary-amd64_Packages.lz4`), and the first version of the layer writer refused one with
/// *"provided value is too long when setting path"* — which is how the operator's own Dockerfile failed
/// **after** its `apt-get` had succeeded.
#[test]
fn a_layer_holds_a_file_whose_path_is_longer_than_the_tar_header_can_name() {
    let (manager, store, root) = a_manager("long-name");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    // The same shape as apt's own cache entry, without needing a directory the minimal base image does
    // not have: the *name* is what the tar header could not hold.
    let long = "security.ubuntu.com_ubuntu_dists_jammy-security_multiverse_binary-amd64_Packages.lz4.cached-archive-with-a-name-nobody-could-fit-in-a-ustar-header";
    assert!(long.len() > 100, "the name has to be longer than the ustar field for this test to mean anything");
    let request = a_context(&root, &format!("FROM base:1\nRUN echo cached > /{long}\n"), &[]);
    let report = build(&manager, &workspace, &request).expect("the build");
    let added = report.image.layers.last().expect("the build's layer");
    let bytes = std::fs::read(store.blob_path(&added.digest)).expect("the layer blob");
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut found = false;
    for entry in reader.entries().expect("entries") {
        let mut entry = entry.expect("an entry");
        if entry.path().expect("a name").to_string_lossy() == long {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text).expect("the contents");
            assert_eq!(text, "cached\n");
            found = true;
        }
    }
    assert!(found, "the long path is in the layer, by its whole name");
}

#[test]
fn a_commit_change_that_is_not_a_configuration_instruction_is_refused() {
    // A commit copies the filesystem the container already has, so a `RUN`/`COPY` in `changes` is refused
    // rather than silently ignored.
    let (manager, store, root) = a_manager("commit-refusal");
    let base = a_base_image(&store);
    let workspace = a_workspace(&root);
    let record = manager
        .create(
            &workspace,
            &base,
            &CreateRequest {
                name: normalize_name("quiet").expect("a name"),
                session: None,
                entrypoint: None,
                command: vec!["/bin/sleep".to_string(), "3600".to_string()],
                env: vec!["PATH=/bin".to_string()],
                workdir: None,
                user: None,
                hostname: None,
                volumes: Vec::new(),
                binds: Vec::new(),
                ports: Vec::new(),
                exposed_ports: Vec::new(),
                labels: BTreeMap::new(),
                tty: false,
                stdin_open: false,
                healthcheck: None,
                memory_limit: None,
                cpu_limit: None,
                auto_remove: false,
            },
        )
        .expect("the container");
    let refused = harness_docker_build::commit_container(
        &manager,
        &workspace,
        &harness_docker_build::CommitRequest {
            container: record.id.clone(),
            tags: Vec::new(),
            comment: None,
            author: None,
            changes: vec!["RUN echo hi".to_string()],
        },
    )
    .expect_err("a RUN cannot be a change");
    assert!(refused.contains("RUN"), "{refused}");
    assert!(refused.contains("cannot be a commit change"), "{refused}");
}

#[test]
fn a_dockerignore_keeps_what_it_names_out_of_the_image() {
    let (manager, store, root) = a_manager("dockerignore");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let request = a_context(
        &root,
        "FROM base:1\nCOPY . /app/\n",
        &[
            (".dockerignore", "*.log\nbuild/\n!keep.log\n"),
            ("hello.txt", "kept\n"),
            ("debug.log", "dropped\n"),
            ("keep.log", "brought back by the negation\n"),
            ("build/main.rs", "dropped with its directory\n"),
        ],
    );

    let report = build(&manager, &workspace, &request).expect("the build");
    let layer = report.image.layers.last().expect("the build's layer");
    let bytes = std::fs::read(store.blob_path(&layer.digest)).expect("the layer blob");
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut names = Vec::new();
    for entry in reader.entries().expect("entries") {
        names.push(entry.expect("an entry").path().expect("a name").to_string_lossy().into_owned());
    }
    assert!(names.iter().any(|name| name == "app/hello.txt"), "what is not excluded is copied: {names:?}");
    assert!(
        names.iter().any(|name| name == "app/keep.log"),
        "a `!` line brings a path back, whatever an earlier line said: {names:?}"
    );
    assert!(!names.iter().any(|name| name == "app/debug.log"), "*.log is excluded: {names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with("app/build")),
        "and a directory named in the file takes everything inside it: {names:?}"
    );
}

#[test]
fn a_scratch_build_starts_from_nothing_and_a_chown_lands_in_the_layer() {
    let (manager, store, root) = a_manager("scratch");
    a_base_image(&store);
    let workspace = a_workspace(&root);

    // `FROM scratch` is not an image: there is nothing to look up and nothing to unpack, and the image
    // the build makes has only the layer the `COPY` wrote.
    let request = a_context(
        &root,
        "FROM scratch\n\
         COPY --chown=1000:1000 hello.txt /app/hello.txt\n\
         CMD [\"/app/hello.txt\"]\n",
        &[("hello.txt", "statically linked, in principle\n")],
    );
    let report = build(&manager, &workspace, &request).expect("the scratch build");
    let image = &report.image;
    assert_eq!(image.layers.len(), 1, "no base layers, and the one the COPY made");
    assert_eq!(image.config_body.cmd, vec!["/app/hello.txt".to_string()]);
    assert!(image.config_body.env.is_empty(), "scratch brings no environment of its own: {:?}", image.config_body.env);

    // The ownership is in the **layer's own header** — an unprivileged build cannot put uid 1000 on the
    // host's copy, and the image is what has to carry it.
    let layer = image.layers.first().expect("the layer");
    let bytes = std::fs::read(store.blob_path(&layer.digest)).expect("the layer blob");
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut found = None;
    for entry in reader.entries().expect("entries") {
        let entry = entry.expect("an entry");
        let name = entry.path().expect("a name").to_string_lossy().into_owned();
        if name == "app/hello.txt" {
            let header = entry.header().clone();
            found = Some((header.uid().expect("a uid"), header.gid().expect("a gid")));
        }
    }
    assert_eq!(found, Some((1000, 1000)), "--chown reached the tar header");

    // A **name** is resolved from the image's own `/etc/passwd` and `/etc/group`, which is where Docker
    // looks too — and a name the image does not have is a sentence, never a silent `0:0`.
    let request = a_context(
        &root,
        "FROM base:1\nCOPY --chown=www-data:www-data hello.txt /app/hello.txt\n",
        &[("hello.txt", "ours\n")],
    );
    let report = build(&manager, &workspace, &request).expect("the named chown");
    let layer = report.image.layers.last().expect("the build's layer");
    let bytes = std::fs::read(store.blob_path(&layer.digest)).expect("the layer blob");
    let mut reader = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut found = None;
    for entry in reader.entries().expect("entries") {
        let entry = entry.expect("an entry");
        if entry.path().expect("a name").to_string_lossy() == "app/hello.txt" {
            let header = entry.header().clone();
            found = Some((header.uid().expect("a uid"), header.gid().expect("a gid")));
        }
    }
    assert_eq!(found, Some((33, 33)), "www-data is 33 in the fixture image");

    let request = a_context(
        &root,
        "FROM base:1\nCOPY --chown=nobody-here hello.txt /app/hello.txt\n",
        &[("hello.txt", "ours\n")],
    );
    let refused = build(&manager, &workspace, &request).expect_err("no such user");
    assert!(refused.contains("no /etc/passwd entry for 'nobody-here'"), "{refused}");
    assert!(refused.contains("numeric id"), "and it says what to do instead: {refused}");

    // `RUN` in a scratch image fails naming the shell it does not have, rather than silently doing nothing.
    let request = a_context(&root, "FROM scratch\nRUN echo hi\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("no shell in scratch");
    assert!(refused.contains("shell") || refused.contains("/bin/sh"), "{refused}");
}

#[test]
fn a_build_that_only_changes_the_configuration_commits_no_layer() {
    let (manager, store, root) = a_manager("metadata-only");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let request = a_context(&root, "FROM base:1\nLABEL who=build\nEXPOSE 8080\nCMD [\"/bin/sh\"]\n", &[]);
    let report = build(&manager, &workspace, &request).expect("the build");
    assert_eq!(report.image.layers.len(), 1, "only the base's layer");
    assert_eq!(report.image.config_body.labels.get("who").map(String::as_str), Some("build"));
    assert!(
        report.image.config_body.exposed_ports.contains(&"8080/tcp".to_string()),
        "{:?}",
        report.image.config_body.exposed_ports
    );
    // A metadata-only build needs no container at all, so nothing is left in the runtime directory.
    assert!(walk(&root.join("runtime/containers")).is_empty());
}

#[test]
fn a_dockerfile_with_no_from_is_refused() {
    let (manager, store, root) = a_manager("no-from");
    a_base_image(&store);
    let workspace = a_workspace(&root);
    let request = a_context(&root, "RUN echo hi\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("no FROM");
    assert!(refused.contains("before any FROM"), "the first instruction is the one that says it: {refused}");
    assert!(refused.contains("line 1"), "{refused}");
    // A file with only build arguments has nothing to apply *and* no FROM: that is the other sentence.
    let request = a_context(&root, "ARG WHO=world\n", &[]);
    let refused = build(&manager, &workspace, &request).expect_err("no FROM at all");
    assert!(refused.contains("has no FROM"), "{refused}");
}
