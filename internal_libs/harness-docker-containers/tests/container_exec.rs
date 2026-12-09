//! The real runtime, run for real: the helper binary, a tiny rootfs built from the host's own shell and
//! loader, and assertions that only a live container can make.
//!
//! These are the tests the spec's §3.4 insisted on — the ones that measure rather than assume. They need
//! what the deployment needs: a host where an unprivileged user namespace may be created. Where it may
//! not, the helper says exactly why (the 24.04 AppArmor profile) and the test fails with that sentence
//! rather than hanging.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_docker_containers::{
    normalize_name, unpack_image, ContainerManager, CreateRequest, ProcessRuntime, VolumeMount, WorkspaceRef,
};
use harness_docker_network::HubNetwork;
use harness_docker_images::{Digest, ImageConfig, ImageDocument, ImageStore, Layer, Platform};

/// A scratch directory of this test's own (the crate's own helper is `#[cfg(test)]`, and an integration
/// test is a separate crate).
fn scratch(tag: &str) -> PathBuf {
    harness_docker_testkit::tidy("harness-container-exec-");
    let thread = std::thread::current().id();
    let dir = std::env::temp_dir().join(format!("harness-container-exec-{tag}-{}-{thread:?}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

/// The host files a container needs to run a shell: the shell, its loader and libc.
///
/// A real image carries its own; this is the smallest thing that behaves like one, and taking it from
/// the host is honest — the test is about the *runtime*, not about where the bytes came from.
fn the_shell() -> Vec<(&'static str, PathBuf, u32)> {
    let candidates: [(&str, &str, u32); 15] = [
        ("bin/sh", "/bin/dash", 0o755),
        // `sleep` and `cat`, for the tests that need a container to **stay up** while it is joined and a
        // file to be read from inside it: both are coreutils, and both link only the libc this image
        // already carries. (A hand-built image with no `sleep` is why the first version of the `exec`
        // tests failed in a way that looked like a kernel refusal: the container had already exited.)
        ("bin/sleep", "/bin/sleep", 0o755),
        ("bin/cat", "/bin/cat", 0o755),
        ("bin/mkdir", "/bin/mkdir", 0o755),
        // `rm`, so a test can delete a file the image has: that is what leaves the whiteout `docker diff`
        // reports as a deletion.
        ("bin/rm", "/bin/rm", 0o755),
        // `stty`, so a test can read a pty's window size from inside the container — the smallest proof
        // that an `exec -t` really got a terminal rather than a pipe.
        ("bin/stty", "/bin/stty", 0o755),
        ("lib/x86_64-linux-gnu/libc.so.6", "/lib/x86_64-linux-gnu/libc.so.6", 0o755),
        ("lib64/ld-linux-x86-64.so.2", "/lib64/ld-linux-x86-64.so.2", 0o755),
        // A container that claims to be a peer has to be able to prove it, and `ping` is the smallest
        // program that does: the relay answers for the gateway, and nothing else on this host can.
        ("bin/ping", "/bin/ping", 0o755),
        ("lib/x86_64-linux-gnu/libcap.so.2", "/lib/x86_64-linux-gnu/libcap.so.2", 0o755),
        ("lib/x86_64-linux-gnu/libidn2.so.0", "/lib/x86_64-linux-gnu/libidn2.so.0", 0o755),
        ("lib/x86_64-linux-gnu/libunistring.so.2", "/lib/x86_64-linux-gnu/libunistring.so.2", 0o755),
        ("lib/x86_64-linux-gnu/libselinux.so.1", "/lib/x86_64-linux-gnu/libselinux.so.1", 0o755),
        ("lib/x86_64-linux-gnu/libpcre2-8.so.0", "/lib/x86_64-linux-gnu/libpcre2-8.so.0", 0o755),
        // `tty`, so a test can prove the container can **name** its terminal: a pty allocated outside the
        // container's own devpts instance is a terminal `[ -t 0 ]` reports and `ttyname` cannot resolve.
        ("bin/tty", "/bin/tty", 0o755),
    ];
    candidates
        .into_iter()
        .map(|(inside, outside, mode)| {
            let source = PathBuf::from(outside);
            assert!(source.is_file(), "this test needs {outside} on the host to build a rootfs from");
            (inside, source, mode)
        })
        .collect()
}

/// An image whose single layer holds the shell, the loader and a marker file, unpacked into the store.
fn an_image(store: &ImageStore, marker: &str) -> ImageDocument {
    let mut builder = tar::Builder::new(Vec::new());
    let mut add = |path: &str, bytes: Vec<u8>, mode: u32| {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        builder.append_data(&mut header, path, bytes.as_slice()).expect("a tar entry");
    };
    for (inside, source, mode) in the_shell() {
        add(inside, std::fs::read(&source).expect("the host file"), mode);
    }
    add("etc/motd", format!("{marker}\n").into_bytes(), 0o644);
    let mut tmp = tar::Header::new_gnu();
    tmp.set_size(0);
    tmp.set_mode(0o1777);
    tmp.set_entry_type(tar::EntryType::Directory);
    tmp.set_cksum();
    builder.append_data(&mut tmp, "tmp", std::io::empty()).expect("a shared temporary directory");
    let tar = builder.into_inner().expect("the archive");
    let layer = store.put_blob_bytes(&tar).expect("the layer");
    let config = store.put_blob_bytes(format!("config {marker}").as_bytes()).expect("the config");
    let image = ImageDocument::new(
        Digest::of_bytes(format!("manifest {marker}").as_bytes()),
        "application/vnd.oci.image.manifest.v1+json",
        Platform::host(),
        config,
        ImageConfig {
            entrypoint: vec!["/bin/sh".to_string()],
            cmd: vec!["-c".to_string(), format!("read m < /etc/motd; echo motd=$m")],
            env: vec!["PATH=/bin".to_string()],
            ..ImageConfig::default()
        },
        vec![Layer { digest: layer, size: tar.len() as u64, media_type: "application/vnd.oci.image.layer.v1.tar".to_string() }],
        "docker.io",
    );
    store.put_image(&image).expect("the image");
    image
}

/// A manager over a scratch database, driven by the **real** helper binary.
fn a_manager(tag: &str) -> (ContainerManager, ImageStore, PathBuf) {
    let root = scratch(tag);
    let store = ImageStore::new(root.join("container-images"));
    let runtime = Arc::new(ProcessRuntime::new(env!("CARGO_BIN_EXE_harness-container-exec")));
    let manager = ContainerManager::new(root.join("runtime/containers"), store.clone(), runtime);
    (manager, store, root)
}

/// A workspace whose root is inside the scratch tree.
fn a_workspace(root: &Path) -> WorkspaceRef {
    let dir = root.join("workspace");
    std::fs::create_dir_all(&dir).expect("the workspace");
    WorkspaceRef { id: "ws-1".to_string(), root: dir }
}

/// A request that runs `script` with the image's `/bin/sh`.
fn a_request(name: &str, script: &str) -> CreateRequest {
    CreateRequest {
        name: normalize_name(name).expect("a name"),
        session: Some("session-1".to_string()),
        entrypoint: Some(vec!["/bin/sh".to_string()]),
        command: vec!["-c".to_string(), script.to_string()],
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
    }
}

/// Create, start and wait for a container, answering what it printed and how it ended.
fn run(manager: &ContainerManager, workspace: &WorkspaceRef, image: &ImageDocument, name: &str, script: &str) -> (String, i32) {
    manager.create(workspace, image, &a_request(name, script)).expect("the create");
    manager.start(workspace, name).expect("the start");
    let finished = manager.wait_for(workspace, name, Some(Duration::from_secs(60))).expect("the wait");
    let exit = finished.exit.clone().expect("an exit status");
    // The status line is what a listing shows: `Exited` for a clean exit, and the code when it failed.
    let expected = if exit.code == 0 { "Exited".to_string() } else { format!("Exited ({})", exit.code) };
    assert_eq!(finished.status_line(), expected);
    (manager.logs(workspace, name, None).expect("the log"), exit.code)
}

/// Every path under `root`, with its mode and owner — what a failed removal needs to explain itself.
fn describe(root: &Path) -> String {
    use std::os::unix::fs::MetadataExt as _;
    fn walk(root: &Path, dir: &Path, depth: usize, lines: &mut Vec<String>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(metadata) = std::fs::symlink_metadata(&path) {
                    lines.push(format!(
                        "{:indent$}{} mode={:o} uid={} gid={}",
                        "",
                        path.strip_prefix(root).unwrap_or(&path).display(),
                        metadata.mode() & 0o7777,
                        metadata.uid(),
                        metadata.gid(),
                        indent = depth * 2
                    ));
                }
                if path.is_dir() && depth < 2 {
                    walk(root, &path, depth + 1, lines);
                }
            }
        }
    }
    let mut lines = Vec::new();
    walk(root, root, 0, &mut lines);
    lines.join("\n")
}

#[test]
fn the_helper_runs_the_process_in_its_own_namespaces_with_root_inside() {
    let (manager, store, root) = a_manager("namespaces");
    let workspace = a_workspace(&root);
    let image = an_image(&store, "hello from the image");

    // Everything this script prints comes from *inside* the container: its uid (root, mapped to the
    // operator outside), its hostname (its name on the workspace's network), PID 1 (itself), the image's
    // file, and a write — which must land in the container's own upper layer.
    let script = r#"
        while read line; do case "$line" in Uid:*) echo "uid=$line";; esac; done < /proc/self/status
        read host < /proc/sys/kernel/hostname; echo "hostname=$host"
        while read line; do case "$line" in Name:*) echo "pid1=$line";; esac; done < /proc/1/status
        read m < /etc/motd; echo "motd=$m"
        echo written by the container > /written
        read w < /written; echo "read back=$w"
    "#;
    let (log, code) = run(&manager, &workspace, &image, "web", script);
    assert_eq!(code, 0, "the container failed:\n{log}");
    assert!(log.contains("uid=Uid:\t0\t0\t0\t0"), "root inside the container:\n{log}");
    assert!(log.contains("hostname=web"), "its own hostname:\n{log}");
    assert!(log.contains("pid1=Name:\tsh"), "the container's process is PID 1 of its namespace:\n{log}");
    assert!(log.contains("motd=hello from the image"), "the image's own file:\n{log}");
    assert!(log.contains("read back=written by the container"), "and it can write to its own root:\n{log}");

    // The write is in the container's overlay upper, and the image's tree is untouched — which is the
    // whole reason the tree is shared and mounted read-only as the lower layer.
    let record = manager.get(&workspace, "web").expect("the record");
    assert!(record.bundle.join("upper/written").is_file(), "the write landed in the overlay's upper");
    let tree = store.root().join("unpacked/sha256").join(image.id.hex());
    assert!(!tree.join("written").exists(), "the image's tree did not change");
    assert_eq!(std::fs::read(tree.join("etc/motd")).expect("the image's file"), b"hello from the image\n");

    // The namespaces died with the container: nothing of it is left running.
    assert_eq!(record.status, harness_docker_containers::Status::Exited);
}

#[test]
fn the_exit_status_is_the_programs_own() {
    let (manager, store, root) = a_manager("exit-status");
    let workspace = a_workspace(&root);
    let image = an_image(&store, "marker");
    let (_, code) = run(&manager, &workspace, &image, "seven", "exit 7");
    assert_eq!(code, 7, "the container's own exit code is what the manager records");

    // And a container killed by a signal reports 128 + the signal, as every shell would.
    //
    // **A namespace init ignores a default-action signal** — the kernel does not terminate PID 1 of a PID
    // namespace on SIGTERM unless the process installed a handler — so a container whose process is a
    // plain `sleep` (or a shell that exec'd it) takes the whole grace period and ends on the SIGKILL, which
    // is what Docker's own `stop` does too. The old expectation here (143) was only reachable by killing
    // the **helper wrapper**, which left the container's PID 1 running after the record said it stopped.
    manager.create(&workspace, &image, &a_request("killed", "sleep 60")).expect("the create");
    manager.start(&workspace, "killed").expect("the start");
    let stopped = manager.stop(&workspace, "killed", Duration::from_millis(300)).expect("the stop");
    let exit = stopped.exit.clone().expect("an exit status");
    // 128 + 9, the OCI convention the helper reports and Docker's `inspect` shows. The `signal` field is
    // empty because what the manager reaps is the **helper**, which reports the container's own end as a
    // code — the container's process really was killed by signal 9, and the code is how that is told.
    assert_eq!(exit.code, 137, "{exit:?}");
    assert_eq!(stopped.status_line(), "Exited (137)");

    // A container whose own PID 1 **handles** SIGTERM stops politely, with its own exit code: proof the
    // signal reaches the container's process and not only a wrapper around it.
    manager
        .create(&workspace, &image, &a_request("polite", "trap 'exit 42' TERM; sleep 60 & wait"))
        .expect("the create");
    manager.start(&workspace, "polite").expect("the start");
    let stopped = manager.stop(&workspace, "polite", Duration::from_secs(5)).expect("the polite stop");
    assert_eq!(stopped.exit, Some(harness_docker_containers::Exit::code(42)));

    // SIGKILL reaches the container's own PID 1 too, and the whole namespace goes with it.
    manager.create(&workspace, &image, &a_request("hard", "sleep 60")).expect("the create");
    manager.start(&workspace, "hard").expect("the start");
    let running = manager.get(&workspace, "hard").expect("the record");
    let init_pid = running.init_pid.expect("the container's own PID 1");
    let helper_pid = running.pid.expect("the helper");
    unsafe { libc::kill(init_pid as libc::pid_t, libc::SIGKILL) };
    let killed = manager.wait_for(&workspace, "hard", Some(Duration::from_secs(10))).expect("the wait");
    assert_eq!(killed.exit.map(|exit| exit.code), Some(137));
    assert!(!std::path::Path::new(&format!("/proc/{init_pid}")).exists(), "the namespace's init is gone");
    assert!(!std::path::Path::new(&format!("/proc/{helper_pid}")).exists(), "the helper died with its container");
}

#[test]
fn a_volume_is_writable_from_inside_and_is_the_operators_own_file_outside() {
    let (manager, store, root) = a_manager("volume");
    let workspace = a_workspace(&root);
    let image = an_image(&store, "marker");
    let mut request = a_request("writer", "echo from the container > /data/note; read n < /data/note; echo note=$n");
    request.volumes = vec![harness_docker_containers::VolumeMount {
        name: "data".to_string(),
        path: "/data".to_string(),
        copy_image_contents: false,
    }];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "writer").expect("the start");
    let finished = manager.wait_for(&workspace, "writer", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&workspace, "writer", None).expect("the log");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "{log}");
    assert!(log.contains("note=from the container"), "{log}");

    // Requirement 9 end to end: the volume is inside the workspace, it survives the container, and the
    // file the container made belongs to the operator (root inside is the operator outside).
    let volume = harness_docker_containers::volume_root(&workspace.root).join("data");
    assert_eq!(std::fs::read_to_string(volume.join("note")).expect("the note"), "from the container\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let owner = std::fs::metadata(volume.join("note")).expect("the note").uid();
        assert_eq!(owner, unsafe { libc::getuid() }, "the file is the operator's own");
    }
    let record = manager.get(&workspace, "writer").expect("the record");
    let tree = describe(&record.bundle);
    manager.remove(&workspace, "writer", false).unwrap_or_else(|err| panic!("the removal: {err}\n{tree}"));
    assert!(volume.join("note").is_file(), "and the volume outlived the container");
}

/// `docker diff`: what the container changed, against the image's tree. The **path** this feeds is
/// Docker's own (`GET /containers/{id}/changes`), and the kinds are the numbers the API writes — which
/// the client prints as `C`, `A` and `D`.
#[test]
fn a_containers_changes_are_its_upper_against_the_images_tree() {
    use harness_docker_containers::ChangeKind;

    let (manager, store, root) = a_manager("changes");
    let workspace = a_workspace(&root);
    let image = an_image(&store, "changes");
    store.put_image(&image).expect("the image");

    // One of each kind, in one script: a file that did not exist, a file the image has, and a deletion.
    let request = a_request(
        "changed",
        "echo new > /added.txt; echo changed >> /etc/motd; rm -f /bin/ping; sleep 60",
    );
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "changed").expect("the start");

    // The script runs *after* the start returns (the helper marks `started` just before `execve`), so the
    // three changes are waited for rather than slept on.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let reported = loop {
        let changes = manager.changes(&workspace, "changed").expect("the changes");
        let reported: Vec<(String, ChangeKind)> =
            changes.iter().map(|change| (change.path.clone(), change.kind.clone())).collect();
        let has = |path: &str, kind: &ChangeKind| {
            reported.iter().any(|(candidate, actual)| candidate == path && actual == kind)
        };
        if has("/added.txt", &ChangeKind::Added)
            && has("/etc/motd", &ChangeKind::Modified)
            && has("/bin/ping", &ChangeKind::Deleted)
        {
            break reported;
        }
        assert!(std::time::Instant::now() < deadline, "the three changes never appeared: {reported:?}");
        std::thread::sleep(Duration::from_millis(50));
    };

    // The deployment's own files are never the container's changes: the runtime mounts them over the
    // image's, and overlayfs copies a file up when something is mounted over it.
    for (path, _) in &reported {
        assert!(
            !matches!(path.as_str(), "/etc/resolv.conf" | "/etc/hostname" | "/etc/hosts"),
            "the harness's own mounts are not the container's changes: {reported:?}"
        );
    }
    assert_eq!(ChangeKind::Added.code(), 1, "the number the API writes for `A`");
    assert_eq!(ChangeKind::Modified.code(), 0, "…for `C`");
    assert_eq!(ChangeKind::Deleted.code(), 2, "…for `D`");

    manager.stop(&workspace, "changed", Duration::from_secs(2)).expect("the stop");
    manager.remove(&workspace, "changed", false).expect("the removal");

    // A container that changed **nothing** reports nothing. This is the other half of the answer and the
    // one a naive walk gets wrong: the helper creates the mount targets `/proc`, `/dev` and `/sys` (the
    // test image has no such directories) and overlayfs records them — and the `/etc` holding the
    // deployment's own `resolv.conf`/`hostname`/`hosts` — in the upper, so a diff that read the upper
    // literally would call the harness's own work the container's changes. Real `docker diff` shows
    // nothing here, and neither does this.
    let quiet = a_request("quiet", "sleep 60");
    manager.create(&workspace, &image, &quiet).expect("the quiet create");
    manager.start(&workspace, "quiet").expect("the quiet start");
    let quiet_changes = manager.changes(&workspace, "quiet").expect("the quiet changes");
    assert!(quiet_changes.is_empty(), "a container that changed nothing: {quiet_changes:?}");
    manager.stop(&workspace, "quiet", Duration::from_secs(2)).expect("the quiet stop");
    manager.remove(&workspace, "quiet", false).expect("the quiet removal");

    // A directory removed and recreated underneath the container is a change, and what the image had in
    // it is a deletion: overlayfs leaves a whiteout per removed entry (and marks the recreated directory
    // opaque), and both are facts about the container rather than the harness.
    let cleared = a_request("cleared", "rm -rf /etc && mkdir /etc && sleep 60");
    manager.create(&workspace, &image, &cleared).expect("the cleared create");
    manager.start(&workspace, "cleared").expect("the cleared start");

    // Waited for, not assumed: `start` returns when the helper writes its `started` marker, which is
    // *before* the container's `execve`, so the script has not necessarily run yet. (The same reason the
    // first container above polls; this one raced until it did too.)
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let changes = manager.changes(&workspace, "cleared").expect("the cleared changes");
        let is_change = |path: &str, kind: ChangeKind| {
            changes.iter().any(|change| change.path == path && change.kind == kind)
        };
        if is_change("/etc", ChangeKind::Modified) && is_change("/etc/motd", ChangeKind::Deleted) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the recreated directory and the file it hid never appeared: {changes:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    manager.stop(&workspace, "cleared", Duration::from_secs(2)).expect("the cleared stop");
    manager.remove(&workspace, "cleared", false).expect("the cleared removal");
}

/// Whether this host has the setuid helper a **uid range** needs (`uidmap`). Without it the range cannot
/// be mapped at all, and the test's job is then to check the sentence that says so.
fn newuidmap_available() -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("newuidmap"))
        .any(|candidate| candidate.is_file())
}

#[test]
fn a_uid_range_lets_a_container_run_as_its_own_user_or_says_what_the_host_needs() {
    let (manager, store, root) = a_manager("uid-range");
    let image = an_image(&store, "range");
    let workspace = a_workspace(&root);
    store.put_image(&image).expect("the image");

    // The container writes the kernel's own answer to "who am I" and stays up, so the file can be read.
    // `/dev/shm` is a tmpfs mounted mode 1777, so uid 1000 can create the proof file without writing to
    // the root-owned root directory.
    let mut request = a_request("ranged", "cat /proc/self/status > /dev/shm/uid.txt; sleep 60");
    request.user = Some("1000:1000".to_string());

    // **Without** a range the mapping cannot represent uid 1000, and the refusal names what would make it
    // work: a container that asks for another user is never quietly run as root.
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "ranged").expect("the spawn");
    let finished = manager.wait_for(&workspace, "ranged", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&workspace, "ranged", None).expect("the log");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(125), "a runtime failure:\n{log}");
    assert!(log.contains("asks to run as 1000:1000"), "{log}");
    assert!(log.contains("--container-uid-range"), "the sentence names the switch: {log}");
    manager.remove(&workspace, "ranged", false).expect("the removal");

    // **With** a range — the operator's own `/etc/subuid` block, named by its size — the same container
    // runs as uid 1000, inside a user namespace where 1000 is a real id from that block.
    let manager = manager.with_uid_range(65536);
    let created = manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "ranged").expect("the spawn");
    if newuidmap_available() {
        let output = manager
            .exec(&workspace, "ranged", &["cat".to_string(), "/dev/shm/uid.txt".to_string()], &[])
            .unwrap_or_else(|err| {
                let log = manager.logs(&workspace, "ranged", None).unwrap_or_default();
                panic!("read what the container wrote about itself: {err}; container log: {log}");
            });
        assert!(output.stdout.contains("Uid:\t1000"), "the container's own process runs as 1000: {:?}", output.stdout);
        assert!(output.stdout.contains("Gid:\t1000"), "{:?}", output.stdout);
        let groups = output.stdout.lines().find_map(|line| line.strip_prefix("Groups:")).expect("the group list");
        assert!(groups.trim().is_empty(), "the host's supplementary groups are not inherited: {:?}", output.stdout);
        // An **exec** runs as the same user, because the document names one.
        let who = manager
            .exec(&workspace, "ranged", &["cat".to_string(), "/proc/self/status".to_string()], &[])
            .unwrap_or_else(|err| panic!("an exec as the container's own user: {err}"));
        assert!(who.stdout.contains("Uid:\t1000"), "{:?}", who.stdout);
        let exec_groups = who.stdout.lines().find_map(|line| line.strip_prefix("Groups:")).expect("the exec group list");
        assert!(exec_groups.trim().is_empty(), "exec clears inherited groups too: {:?}", who.stdout);
        manager.stop(&workspace, "ranged", Duration::from_secs(2)).expect("the stop");
    } else {
        // This host has no `newuidmap`: the sentence names the package, which is the honest answer to "why
        // can this image not run as its own user here".
        let finished = manager.wait_for(&workspace, "ranged", Some(Duration::from_secs(60))).expect("the wait");
        let log = manager.logs(&workspace, "ranged", None).expect("the log");
        assert_eq!(finished.exit.map(|exit| exit.code), Some(125), "a runtime failure:\n{log}");
        assert!(log.contains("newuidmap"), "{log}");
        assert!(log.contains("uidmap"), "the sentence names the package to install: {log}");
    }
    manager.remove(&workspace, "ranged", false).expect("the removal");
    assert!(!created.bundle.exists(), "and leaves nothing behind");
}

#[test]
fn a_build_layer_is_streamed_inside_its_uid_namespace_and_can_be_removed() {
    if !newuidmap_available() {
        return;
    }
    let (manager, store, root) = a_manager("ranged-upper");
    let image = an_image(&store, "range-upper");
    let workspace = a_workspace(&root);
    let manager = manager.with_uid_range(65536);
    let mut request = a_request("private", "mkdir -m 700 /tmp/private; echo secret > /tmp/private/file; sleep 60");
    // **gid `0`, not `1000`** — the shape a real image produces and the one that broke the cleanup. The
    // container's gid `0` is mapped to the *operator's own gid*, so the directory apt creates arrives on
    // the host as `<subuid>:<the operator's gid>`: the operator is not the owner, but it **is** in the
    // file's group, and POSIX applies the matching class instead of falling through to `other`.
    request.user = Some("1000:0".to_string());
    let created = manager.create(&workspace, &image, &request).expect("create ranged container");
    manager.start(&workspace, "private").expect("start ranged container");
    std::thread::sleep(Duration::from_millis(100));

    // The host cannot walk `/tmp/private` (it belongs to a subuid and is mode 0700), but the helper joins
    // the mapped user namespace and streams the exact upper as a layer.
    let mut bytes = Vec::new();
    assert!(manager.archive_upper(&workspace, "private", &BTreeMap::new(), &mut bytes).expect("archive the upper"));
    let mut archive = tar::Archive::new(std::io::Cursor::new(bytes));
    let mut found = false;
    let mut names = Vec::new();
    for entry in archive.entries().expect("layer entries") {
        let mut entry = entry.expect("a layer entry");
        let path = entry.path().expect("entry path").into_owned();
        names.push(path.display().to_string());
        if path == std::path::Path::new("tmp/private/file") {
            use std::io::Read as _;
            let mut contents = String::new();
            entry.read_to_string(&mut contents).expect("the file bytes");
            assert_eq!(contents, "secret\n");
            found = true;
        }
    }
    assert!(found, "the mapped user's private file is in the layer; entries={names:?}; log={}", manager.logs(&workspace, "private", None).unwrap_or_default());

    // The trap, asserted rather than assumed: a host path the operator does not own but does share a
    // group with. If this ever changes shape, the cleanup assertion below stops being the interesting one.
    {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = std::fs::metadata(created.bundle.join("upper/tmp/private")).expect("the private dir on the host");
        assert_ne!(metadata.uid(), unsafe { libc::getuid() }, "the private directory is a subuid's, not the operator's");
        assert_eq!(metadata.gid(), unsafe { libc::getgid() }, "and its group is the operator's own gid");
        assert_eq!(metadata.mode() & 0o777, 0o700, "mode 0700 is what makes it unreadable");
    }

    // No explicit preparation here: `remove` is the production path (the builder takes it after a commit),
    // and it is the path that used to fail with `Permission denied` on exactly this tree.
    manager.stop(&workspace, "private", Duration::from_secs(2)).expect("stop");
    manager.remove(&workspace, "private", false).expect("remove the bundle");
    assert!(!created.bundle.exists());
}

#[test]
fn an_image_that_asks_for_another_user_is_refused_with_a_sentence() {
    let (manager, store, root) = a_manager("other-user");
    let workspace = a_workspace(&root);
    let image = an_image(&store, "marker");
    let mut request = a_request("nobody", "echo should not run");
    request.user = Some("1000:1000".to_string());
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "nobody").expect("the spawn");
    let finished = manager.wait_for(&workspace, "nobody", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&workspace, "nobody", None).expect("the log");

    // A rootless container maps one user: root inside is the operator. Saying so is better than running
    // the image as root while it asked for somebody else.
    assert_eq!(finished.exit.map(|exit| exit.code), Some(125), "a runtime failure:\n{log}");
    assert!(log.contains("asks to run as 1000:1000"), "{log}");
    assert!(log.contains("maps one user"), "{log}");
    assert!(!log.contains("should not run"), "the program never ran");
}

#[test]
fn the_unpacked_tree_the_helper_mounts_is_the_one_the_store_built() {
    let (_, store, _root) = a_manager("tree");
    let image = an_image(&store, "marker");
    let target = store.root().join("unpacked/sha256").join(image.id.hex());
    let unpacked = unpack_image(&store, &image, &target).expect("the unpack");
    assert!(!unpacked.reused, "the first unpack builds the tree");
    assert!(target.join("bin/sh").is_file());
    assert!(target.join("etc/motd").is_file());
    // The same call a second time is free, which is what makes every container of an image share it.
    let again = unpack_image(&store, &image, &target).expect("the second unpack");
    assert!(again.reused);
    assert_eq!(again.files, 0);
}

#[test]
fn a_container_joins_the_workspaces_network_as_a_peer() {
    let hub = harness_vm_network::engine::NetworkHub::new(harness_vm_network::engine::NetworkSettings::default());
    let (manager, store, root) = a_manager("network");
    let workspace = a_workspace(&root);
    let image = an_image(&store, "marker");
    let manager = manager.with_network(std::sync::Arc::new(HubNetwork::new(hub.clone())));

    // What the container can see from inside: its interface (created in its own network namespace), the
    // route out, and a real ICMP echo the **relay** answers. Nothing else on this host knows that
    // address, so an answer is proof the container is a peer rather than a NAT.
    let gateway = hub.reserve_local_peer("probe").expect("the relay's own address").gateway;
    let script = r#"
        while read line; do case "$line" in *tap0:*) echo "dev=$line";; esac; done < /proc/net/dev
        while read line; do case "$line" in *00000000*) echo "route=$line";; esac; done < /proc/net/route
        if ping -c 1 -W 3 GATEWAY > /ping.txt 2>&1; then echo "gw=answered"; else echo "gw=silent"; fi
        while read line; do echo "ping: $line"; done < /ping.txt
    "#
    .replace("GATEWAY", &gateway.to_string());
    let request = a_request("peer", &script);
    let created = manager.create(&workspace, &image, &request).expect("the create");

    // The address is leased at **create** and lives in the record, because `start` is a different call
    // and both need it.
    let reservation = created.network.clone().expect("the container was leased an address");
    assert!(reservation.cidr.starts_with(&gateway.to_string()[..gateway.to_string().rfind('.').expect("a dot")]), "{reservation:?}");
    assert_eq!(reservation.name, "peer");

    manager.start(&workspace, "peer").expect("the start");
    let finished = manager.wait_for(&workspace, "peer", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&workspace, "peer", None).expect("the log");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "{log}");
    assert!(log.contains("dev=") && log.contains("tap0:"), "the container has the interface:\n{log}");
    assert!(log.contains("route="), "and a route out of its namespace:\n{log}");
    assert!(log.contains("gw=answered"), "the relay answered the gateway:\n{log}");

    // Removing it gives the address back, and the container is gone from its workspace.
    manager.remove(&workspace, "peer", false).expect("the removal");
    assert_eq!(manager.list(&workspace).expect("the listing"), Vec::new());
}

#[test]
fn a_container_can_use_its_own_loopback() {
    // A container's network namespace is **fresh**, and a fresh namespace starts with `lo` down and
    // without its address: the kernel assigns `127.0.0.1/8` to loopback when the interface is brought
    // up, so until then a process inside cannot even bind it. Measured before this: an image whose
    // entrypoint binds loopback died at start-up with `OSError: [Errno 99] Cannot assign requested
    // address` (`python3 -m http.server --bind 127.0.0.1`), which is most images that serve anything.
    // `harness-container-exec` now brings `lo` up as it joins the network — the same call the sandbox
    // wrapper makes for a command's own namespace.
    let hub = harness_vm_network::engine::NetworkHub::new(harness_vm_network::engine::NetworkSettings::default());
    let (manager, store, root) = a_manager("loopback");
    let workspace = a_workspace(&root);
    let image = an_image(&store, "marker");
    let manager = manager.with_network(std::sync::Arc::new(HubNetwork::new(hub)));

    // Loopback answers an echo (the address is assigned, the interface is up, and the local delivery
    // path works), and it reports itself up. Both are what a bind needs; the ping fails with "Network
    // is unreachable" while `lo` is down, which is what this pins.
    let script = r#"
        if ping -c 1 -W 2 127.0.0.1 > /loop.txt 2>&1; then echo "lo=answered"; else echo "lo=silent"; fi
        while read line; do echo "lo: $line"; done < /loop.txt
        echo "lo-state=$(cat /sys/class/net/lo/operstate)"
    "#;
    manager.create(&workspace, &image, &a_request("loop", script)).expect("the create");
    manager.start(&workspace, "loop").expect("the start");
    let finished = manager.wait_for(&workspace, "loop", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&workspace, "loop", None).expect("the log");

    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "{log}");
    assert!(log.contains("lo=answered"), "the container's own loopback answers it:\n{log}");
    assert!(log.contains("lo-state=unknown"), "and `lo` is up (no carrier state, as for any loopback):\n{log}");
}

#[test]
fn a_container_of_another_workspace_is_out_of_reach() {
    let hub = harness_vm_network::engine::NetworkHub::new(harness_vm_network::engine::NetworkSettings::default());
    let (manager, store, root) = a_manager("isolation");
    let first = a_workspace(&root);
    let second = WorkspaceRef { id: "ws-2".to_string(), root: first.root.clone() };
    let manager = manager.with_network(std::sync::Arc::new(HubNetwork::new(hub)));
    let image = an_image(&store, "marker");

    // A container in the **other** workspace, staying up so the probe has something to fail to reach.
    let other = manager.create(&second, &image, &a_request("other", "sleep 30")).expect("the create");
    let other_address = other.network.as_ref().expect("an address").cidr.clone();
    let other_ip = other_address.split('/').next().expect("an address").to_string();
    let gateway = other.network.as_ref().expect("an address").gateway.clone();
    manager.start(&second, "other").expect("the start");

    // The probe, in the first workspace: it must reach its own gateway — the relay — and must not reach
    // the container of a workspace that is not its own, by address **or** by name.
    let script = format!(
        r#"
        if ping -c 1 -W 2 {other_ip} > /cross.txt 2>&1; then echo "cross=answered"; else echo "cross=silent"; fi
        if ping -c 1 -W 3 {gateway} > /own.txt 2>&1; then echo "own=answered"; else echo "own=silent"; fi
        nslookup() {{ :; }}
        while read line; do case "$line" in *ctr-other*) echo "resolved=$line";; esac; done < /etc/hosts
    "#
    );
    let request = a_request("probe", &script);
    manager.create(&first, &image, &request).expect("the create");
    manager.start(&first, "probe").expect("the start");
    let finished = manager.wait_for(&first, "probe", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&first, "probe", None).expect("the log");

    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "{log}");
    assert!(log.contains("own=answered"), "the relay answers its own workspace:\n{log}");
    assert!(log.contains("cross=silent"), "and nothing answers for the other one:\n{log}");
    assert!(!log.contains("resolved="), "the other workspace's name is not in this one's hosts file:\n{log}");

    // The other container is still running and untouched by the probe's inability to reach it.
    let other = manager.get(&second, "other").expect("the other container");
    assert!(other.status.is_running(), "the other workspace's container is still up");
    manager.stop(&second, "other", Duration::from_secs(5)).expect("the stop");
}

#[test]
fn a_bare_command_name_is_found_on_the_container_s_path() {
    // `execve` does not search `PATH`, and Docker's runtime does: `docker run alpine sleep 300` runs
    // `/bin/sleep` out of the image. A real client found the gap — the container exited 127 with
    // *"cannot run 'sleep': No such file or directory"* — and every fixture here names `/bin/sh`, which is
    // why nothing caught it. This runs a command with **no slash** in the image's own `PATH`.
    let (manager, store, root) = a_manager("path-search");
    let image = an_image(&store, "path-search");
    let workspace = a_workspace(&root);

    let mut request = a_request("bare", "echo ran=$0");
    // `Some([])` is Docker's `--entrypoint ""`: the image's own entrypoint is dropped, so the bare command
    // is the whole argv. (`None` would mean "keep the image's `/bin/sh`", which would run `sh` as a script
    // file.)
    request.entrypoint = Some(Vec::new());
    // No slash, and `sh` is at `/bin/sh` in this image: the runtime has to find it through `PATH`.
    request.command = vec!["sh".to_string(), "-c".to_string(), "echo bare=found".to_string()];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "bare").expect("the start");
    let finished = manager.wait_for(&workspace, "bare", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&workspace, "bare", None).expect("the log");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "a bare name runs:\n{log}");
    assert!(log.contains("bare=found"), "{log}");

    // A command that is not there is still 127, and the sentence names what the caller asked for — not a
    // path the runtime invented while searching.
    let mut missing = a_request("missing", "true");
    missing.entrypoint = Some(Vec::new());
    missing.command = vec!["definitely-not-here".to_string()];
    manager.create(&workspace, &image, &missing).expect("the create");
    manager.start(&workspace, "missing").expect("the start");
    let finished = manager.wait_for(&workspace, "missing", Some(Duration::from_secs(60))).expect("the wait");
    let log = manager.logs(&workspace, "missing", None).expect("the log");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(127), "{log}");
    assert!(log.contains("cannot run 'definitely-not-here'"), "{log}");
}

#[test]
fn a_command_can_be_run_inside_a_running_container_and_sees_what_it_sees() {
    // `docker exec` and the agent's `container_exec` tool, live: the command is forked **inside** the
    // container's namespaces by joining them with `setns`. What this test proves is exactly what only a
    // live container can: the command runs in the container's PID namespace (it finds the container's own
    // process as PID 1), in its UTS namespace (its hostname), against its filesystem (the image's
    // `/etc/motd`), and as the mapped root (uid 0 inside).
    let (manager, store, root) = a_manager("exec-inside");
    let image = an_image(&store, "exec-inside");
    let workspace = a_workspace(&root);

    // A container that stays up long enough to be joined.
    let mut request = a_request("keeper", "");
    request.entrypoint = Some(vec!["/bin/sh".to_string()]);
    request.command = vec!["-c".to_string(), "sleep 60".to_string()];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "keeper").expect("the start");

    let listing = |label: &str, command: &[&str]| -> (String, i32) {
        let output = manager
            .exec(
                &workspace,
                "keeper",
                &command.iter().map(|word| word.to_string()).collect::<Vec<_>>(),
                &[],
            )
            .unwrap_or_else(|err| panic!("{label}: {err}"));
        (format!("{}{}", output.stdout, output.stderr), output.exit.code)
    };

    // The container's own facts, read from inside it.
    let (inside, code) = listing(
        "the namespace probe",
        &[
            "sh",
            "-c",
            "read m < /etc/motd; echo motd=$m; read one < /proc/1/status; echo one=$one; read h < /proc/sys/kernel/hostname; echo host=$h; read map < /proc/self/uid_map; echo uidmap=$map; echo self=$$",
        ],
    );
    assert_eq!(code, 0, "{inside}");
    assert!(inside.contains("motd=exec-inside"), "the image's own file: {inside}");
    // `/proc/1/status` is the container's own process — its `/bin/sh` (dash may or may not `exec` the
    // single command, so the name is whichever of the two it chose) — and never the host's `systemd`.
    assert!(inside.contains("one=Name:"), "PID 1 is readable from inside: {inside}");
    assert!(!inside.contains("one=Name:\tsystemd"), "PID 1 is the container's, not the host's: {inside}");
    // The hostname is the container's name (its DNS name on the workspace's network is `ctr-<name>`; the
    // UTS namespace carries the plain one).
    assert!(inside.contains("host=keeper"), "the container's hostname: {inside}");
    assert!(
        inside.contains("uidmap=0 ") && inside.contains(" 1"),
        "the container's own user namespace — root inside is one uid outside: {inside}"
    );
    // …and the command is in the container's PID namespace, where its pid is a small one.
    let self_line = inside.lines().find(|line| line.starts_with("self=")).unwrap_or("self=9999");
    let pid: i32 = self_line.trim_start_matches("self=").parse().unwrap_or(9999);
    assert!((1..100).contains(&pid), "the command is in the container's pid namespace: {inside}");

    // The running container is not disturbed by being joined: it is still running afterwards, and its own
    // log is still its own.
    let record = manager.get(&workspace, "keeper").expect("the container");
    assert!(record.status.is_running(), "an exec is not a lifecycle event");

    // A command that fails reports its own exit code, and one the image does not have is 127 — the same
    // numbers a shell gives, which is what an agent branches on.
    let (_, code) = listing("a failing command", &["/bin/sh", "-c", "exit 3"]);
    assert_eq!(code, 3);
    let (output, code) = listing("a missing command", &["definitely-not-here"]);
    assert_eq!(code, 127, "{output}");
    assert!(output.contains("cannot run 'definitely-not-here'"), "{output}");

    manager.stop(&workspace, "keeper", Duration::from_secs(5)).expect("the stop");
    // A container that is not running has no namespaces to join, and the sentence says which state it is
    // in rather than "not found".
    let refused = manager
        .exec(&workspace, "keeper", &["echo".to_string(), "hi".to_string()], &[])
        .expect_err("a stopped container cannot be joined");
    assert!(refused.contains("is Exited (143)") || refused.contains("cannot be run inside it"), "{refused}");
    assert!(refused.contains("keeper"), "{refused}");
}

#[test]
fn what_an_exec_writes_is_on_the_containers_own_filesystem() {
    // The point of joining the mount namespace: the command sees the container's overlay — the image's
    // files as the lower layer and the container's own writes as the upper — and what it writes is what
    // the container's own process (and the next exec) reads. A copy of the filesystem would pass a
    // "the file is there" test and fail this one.
    let (manager, store, root) = a_manager("exec-filesystem");
    let image = an_image(&store, "exec-filesystem");
    let workspace = a_workspace(&root);

    let mut request = a_request("keeper", "");
    request.entrypoint = Some(vec!["/bin/sh".to_string()]);
    // The container's own process writes a file, waits, then reads what the exec wrote and prints it: the
    // two processes share one filesystem or this hangs and prints nothing.
    request.command = vec![
        "-c".to_string(),
        "echo from-the-container > /shared.txt; while [ ! -f /from-exec.txt ]; do sleep 0.1; done; echo saw=$(cat /from-exec.txt)"
            .to_string(),
    ];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "keeper").expect("the start");

    // The exec writes a file and reads the container's.
    let output = manager
        .exec(
            &workspace,
            "keeper",
            &[
                "sh".to_string(),
                "-c".to_string(),
                "echo from-the-exec > /from-exec.txt; while [ ! -f /shared.txt ]; do sleep 0.1; done; read s < /shared.txt; echo got=$s"
                    .to_string(),
            ],
            &[],
        )
        .expect("the exec");
    assert_eq!(output.exit.code, 0, "{}{}", output.stdout, output.stderr);
    assert!(
        output.stdout.contains("got=from-the-container"),
        "the exec reads what the container's own process wrote: {}",
        output.stdout
    );

    // …and the container's own process reads what the exec wrote, which is the other direction.
    let finished = manager
        .wait_for(&workspace, "keeper", Some(Duration::from_secs(30)))
        .expect("the wait");
    let log = manager.logs(&workspace, "keeper", None).expect("the log");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "{log}");
    assert!(log.contains("saw=from-the-exec"), "the container read the exec's file: {log}");
}

#[test]
fn a_healthcheck_runs_inside_the_container_and_the_record_shows_what_it_said() {
    let (manager, store, root) = a_manager("healthcheck");
    let image = an_image(&store, "healthcheck");
    let workspace = a_workspace(&root);
    // The check is a real command **inside** the container: `test -f /healthy` fails until the test
    // creates the file with an exec, exactly as an operator would.
    let mut request = a_request("checked", "");
    request.entrypoint = Some(vec!["/bin/sleep".to_string()]);
    request.command = vec!["120".to_string()];
    request.env = vec!["PATH=/bin".to_string()];
    request.healthcheck = Some(harness_docker_images::Healthcheck {
        test: vec!["CMD-SHELL".to_string(), "test -f /healthy".to_string()],
        interval_ns: 100_000_000,
        timeout_ns: 5_000_000_000,
        start_period_ns: 0,
        retries: 2,
    });
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "checked").expect("the start");

    // Two failures in a row make it **unhealthy**, and the log holds what the check actually said.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let record = loop {
        let record = manager.get(&workspace, "checked").expect("the record");
        if record.health.as_ref().map(|health| health.status) == Some(harness_docker_containers::HealthStatus::Unhealthy) {
            break record;
        }
        assert!(std::time::Instant::now() < deadline, "the check never failed twice: {:?}", record.health);
        std::thread::sleep(Duration::from_millis(50));
    };
    let health = record.health.clone().expect("the health");
    assert!(health.failing_streak >= 2, "{health:?}");
    assert!(
        health.log.iter().all(|check| check.exit_code != 0),
        "the check failed because the file was not there: {health:?}"
    );

    // Make the check pass, and the container becomes healthy on its own: the runner is a real periodic
    // exec, not a stored field.
    manager
        .exec(&workspace, "checked", &["sh".to_string(), "-c".to_string(), "echo ok > /healthy".to_string()], &[])
        .expect("create the file the check looks for");
    let record = loop {
        let record = manager.get(&workspace, "checked").expect("the record");
        if record.health.as_ref().map(|health| health.status) == Some(harness_docker_containers::HealthStatus::Healthy) {
            break record;
        }
        assert!(std::time::Instant::now() < deadline, "the check never passed: {:?}", record.health);
        std::thread::sleep(Duration::from_millis(50));
    };
    let health = record.health.clone().expect("the health");
    assert_eq!(health.failing_streak, 0, "a success clears the failures");
    assert_eq!(health.log.last().map(|check| check.exit_code), Some(0));
    assert!(!health.log.last().expect("a check").end.is_empty(), "a check records when it ran");

    // A stop ends the runner, and the last verdict stays on the record for `inspect`.
    manager.stop(&workspace, "checked", Duration::from_secs(2)).expect("the stop");
    let stopped = manager.get(&workspace, "checked").expect("the stopped record");
    assert_eq!(stopped.status, harness_docker_containers::Status::Exited);
    assert!(stopped.health.is_some(), "the last verdict is kept");
    manager.remove(&workspace, "checked", false).expect("the removal");
}

#[test]
fn docker_cp_archives_a_running_and_a_stopped_container() {
    let (manager, store, root) = a_manager("cp-archive");
    let image = an_image(&store, "cp-archive");
    let workspace = a_workspace(&root);
    let mut request = a_request("copier", "");
    request.entrypoint = Some(vec!["/bin/sleep".to_string()]);
    request.command = vec!["300".to_string()];
    request.env = vec!["PATH=/bin".to_string()];
    store.put_image(&image).expect("the image");
    let created = manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "copier").expect("the start");
    std::thread::sleep(Duration::from_millis(100));
    let running = manager.get(&workspace, "copier").expect("the running record");
    let pid = running.pid.expect("the helper pid");
    let log = manager.logs(&workspace, "copier", None).expect("the log");
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists(), "the helper already exited: {log}");
    manager
        .exec(
            &workspace,
            "copier",
            &["sh".to_string(), "-c".to_string(), "echo from-container > /from-container.txt".to_string()],
            &[],
        )
        .expect("write the file the running archive will copy out");

    // GET from a **running** container: the helper joins the container's mount namespace and tars the
    // merged view, not the host's copy of the bundle.
    let archive = manager.archive_out(&workspace, "copier", "/from-container.txt").expect("copy out while running");
    let mut reader = tar::Archive::new(std::io::Cursor::new(archive));
    let mut entry = reader.entries().expect("entries").next().expect("the file").expect("the entry");
    assert_eq!(entry.path().expect("the path").to_string_lossy(), "from-container.txt");
    let mut contents = String::new();
    std::io::Read::read_to_string(&mut entry, &mut contents).expect("the contents");
    assert_eq!(contents, "from-container
");

    // PUT into the running merged view: it is visible to a later exec and the container's own process.
    fn tar_with(name: &str, contents: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, contents).expect("an archive entry");
        builder.into_inner().expect("the tar")
    }
    manager
        .archive_in(&workspace, "copier", "/", &tar_with("from-host.txt", b"from-host
"))
        .expect("copy in while running");
    let output = manager
        .exec(&workspace, "copier", &["cat".to_string(), "/from-host.txt".to_string()], &[])
        .expect("read the copied file inside the container");
    assert_eq!(output.stdout, "from-host
");

    // A stopped container has no mounted merged view: the one-shot helper makes the overlay mount, does
    // the same safe tar operation, and exits. The next start sees what was copied into its upper.
    let old = manager.get(&workspace, "copier").expect("the running record");
    let old_init = old.init_pid.expect("the running init pid");
    let old_helper = old.pid.expect("the running helper pid");
    manager.stop(&workspace, "copier", Duration::from_secs(1)).expect("the stop");
    assert!(!std::path::Path::new(&format!("/proc/{old_init}")).exists(), "the old container init survived stop (helper {old_helper})");
    let stopped = manager.archive_out(&workspace, "copier", "/from-host.txt").expect("copy out while stopped");
    let mut reader = tar::Archive::new(std::io::Cursor::new(stopped));
    let mut entry = reader.entries().expect("entries").next().expect("the file").expect("the entry");
    let mut contents = String::new();
    std::io::Read::read_to_string(&mut entry, &mut contents).expect("the contents");
    assert_eq!(contents, "from-host
");
    manager
        .archive_in(&workspace, "copier", "/", &tar_with("stopped-copy.txt", b"still here
"))
        .expect("copy in while stopped");
    let stopped_written = manager.archive_out(&workspace, "copier", "/stopped-copy.txt").expect("read the stopped write back");
    let mut reader = tar::Archive::new(std::io::Cursor::new(stopped_written));
    let mut entry = reader.entries().expect("entries").next().expect("the file").expect("the entry");
    let mut contents = String::new();
    std::io::Read::read_to_string(&mut entry, &mut contents).expect("the copied bytes");
    assert_eq!(contents, "still here\n");
    manager.start(&workspace, "copier").expect("the restart");
    std::thread::sleep(Duration::from_millis(100));
    let record = manager.get(&workspace, "copier").expect("the restarted record");
    assert!(
        record.init_pid.map(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists()).unwrap_or(false),
        "the restarted init exited: pid={:?} init={:?} log={}",
        record.pid,
        record.init_pid,
        manager.logs(&workspace, "copier", None).expect("the restart log")
    );
    let pid = record.pid.expect("the helper pid");
    let init_pid = record.init_pid.expect("the init pid");
    assert_ne!(pid, init_pid, "the container's PID 1 is a child of its namespace-holding helper");
    let ns = |pid: u32, name: &str| std::fs::read_link(format!("/proc/{pid}/ns/{name}"))
        .map(|path| path.display().to_string()).unwrap_or_else(|err| format!("{err}"));
    let status = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/status"))
        .map(|text| text.lines().filter(|line| line.starts_with("Uid:") || line.starts_with("NSpid:")).collect::<Vec<_>>().join(";"))
        .unwrap_or_else(|err| format!("{err}"));
    let prior = manager
        .exec(&workspace, "copier", &["cat".to_string(), "/from-host.txt".to_string()], &[])
        .expect("the restarted container sees the running copy");
    let restart_log = manager.logs(&workspace, "copier", None).expect("the restart log");
    assert_eq!(prior.stdout, "from-host\n", "exit={} stderr={} log={restart_log}", prior.exit.code, prior.stderr);
    let output = manager
        .exec(&workspace, "copier", &["cat".to_string(), "/stopped-copy.txt".to_string()], &[])
        .unwrap_or_else(|err| panic!("{err}; helper pid={pid} {} mnt={} user={}; init pid={init_pid} {}", status(pid), ns(pid, "mnt"), ns(pid, "user"), status(init_pid)));
    assert_eq!(output.stdout, "still here
", "exit={} stderr={}", output.exit.code, output.stderr);

    manager.stop(&workspace, "copier", Duration::from_secs(1)).expect("the final stop");
    manager.remove(&workspace, "copier", false).expect("the remove");
    assert!(!created.bundle.exists(), "the test leaves no bundle behind");
}

#[test]
fn an_exec_takes_environment_variables_over_the_containers_own() {
    // `docker exec -e NAME=value`, and the agent's `container_exec` with an `env`: the container's own
    // environment is the base and the caller's pairs win, which is what makes a one-off command able to
    // be told something without baking it into the image.
    let (manager, store, root) = a_manager("exec-env");
    let image = an_image(&store, "exec-env");
    let workspace = a_workspace(&root);

    let mut request = a_request("keeper", "");
    request.entrypoint = Some(vec!["/bin/sh".to_string()]);
    request.command = vec!["-c".to_string(), "sleep 60".to_string()];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "keeper").expect("the start");

    let run = |command: &[&str], env: &[&str]| -> String {
        let command: Vec<String> = command.iter().map(|word| word.to_string()).collect();
        let env: Vec<String> = env.iter().map(|pair| pair.to_string()).collect();
        let output = manager.exec(&workspace, "keeper", &command, &env).expect("the exec");
        format!("{}{}", output.stdout, output.stderr)
    };

    // The image's own `PATH` is there, and the override is added to it.
    let without = run(&["sh", "-c", "echo greeting=[$GREETING] path=$PATH"], &[]);
    assert!(without.contains("greeting=[]"), "the container has no GREETING of its own: {without}");
    assert!(without.contains("path=/bin"), "and it keeps the image's PATH: {without}");

    let with = run(&["sh", "-c", "echo greeting=$GREETING"], &["GREETING=hi"]);
    assert!(with.contains("greeting=hi"), "the caller's value is what the command sees: {with}");

    // A name the container already has is **overridden**, not appended: two values for one name would be
    // two answers to the same question. (The program is named by its absolute path here, because replacing
    // `PATH` also tells the runtime where to look for a bare command — which is the honest half of the same
    // rule: `PATH=/nowhere` and `sh` do not go together.)
    let overridden = run(&["/bin/sh", "-c", "echo path=$PATH"], &["PATH=/nowhere"]);
    assert!(overridden.contains("path=/nowhere"), "{overridden}");
    assert!(!overridden.contains("/bin/sh"), "the container's own value was replaced: {overridden}");

    // A pair with no `=` is dropped rather than forwarded as a broken value.
    let broken = run(&["sh", "-c", "echo ok"], &["NOTAPAIR"]);
    assert!(broken.contains("ok"), "{broken}");
}

#[test]
fn an_exec_can_have_a_terminal_inside_the_container() {
    // `docker exec -it`: the command's stdin and stdout are a **pty** of the container's own, which is
    // what a program that insists on a terminal needs (`[ -t 0 ]` is the smallest proof). The helper relays
    // that pty to its own stdio, so what the caller reads is what the terminal printed.
    let (manager, store, root) = a_manager("exec-tty");
    let image = an_image(&store, "exec-tty");
    let workspace = a_workspace(&root);

    let mut request = a_request("keeper", "");
    request.entrypoint = Some(vec!["/bin/sh".to_string()]);
    request.command = vec!["-c".to_string(), "sleep 60".to_string()];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "keeper").expect("the start");

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
    let (text, exit) = runtime.block_on(async {
        use tokio::io::AsyncReadExt as _;
        let mut process = manager
            .exec_stream(
                &workspace,
                "keeper",
                &[
                    "sh".to_string(),
                    "-c".to_string(),
                    "if [ -t 0 ]; then echo tty=yes; else echo tty=no; fi; stty size".to_string(),
                ],
                true,
                &[],
            )
            .expect("the interactive exec");
        let mut stdout = process.take_stdout().expect("the pty");
        let mut text = String::new();
        stdout.read_to_string(&mut text).await.expect("the terminal's output");
        let exit = process.wait().await.expect("the exit");
        (text, exit.code)
    });
    assert_eq!(exit, 0, "{text}");
    assert!(text.contains("tty=yes"), "the command has a terminal inside the container: {text}");
    // …and the terminal has a **size**: the default 80x24 the helper sets, which a client may change.
    assert!(text.contains("24 80"), "a terminal with a window: {text}");
}

#[test]
fn a_container_that_asks_to_be_removed_is_gone_when_it_ends() {
    // Docker's `--rm` (the tool's `remove: true`): the container is removed as soon as its process ends,
    // so a run-and-forget command leaves nothing behind — and its volumes stay, because a volume is data.
    let (manager, store, root) = a_manager("auto-remove");
    let image = an_image(&store, "auto-remove");
    let workspace = a_workspace(&root);

    let mut request = a_request("one-shot", "echo done");
    request.auto_remove = true;
    request.volumes = vec![VolumeMount {
        name: "keep-me".to_string(),
        path: "/data".to_string(),
        copy_image_contents: false,
    }];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "one-shot").expect("the start");

    let finished = manager.wait_for(&workspace, "one-shot", Some(Duration::from_secs(60))).expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "it ran");
    assert!(finished.auto_remove, "the record said so");

    // Gone: not in the listing, not by name, and no bundle left on disk.
    assert!(manager.list(&workspace).expect("the listing").is_empty(), "the container was removed");
    assert!(manager.get(&workspace, "one-shot").is_err(), "and it cannot be found");
    assert!(
        workspace.root.join(".harness/containers/volumes/keep-me").is_dir(),
        "`--rm` removes the container, never the volume: {}",
        workspace.root.display()
    );

    // A container that did **not** ask for it stays, which is the other half of the flag.
    let mut ordinary = a_request("stays", "echo done");
    ordinary.volumes = Vec::new();
    manager.create(&workspace, &image, &ordinary).expect("the create");
    manager.start(&workspace, "stays").expect("the start");
    manager.wait_for(&workspace, "stays", Some(Duration::from_secs(60))).expect("the wait");
    assert_eq!(manager.list(&workspace).expect("the listing").len(), 1, "an ordinary container stays");
}

/// Wait for the container's log to carry `needle`, then answer it: the terminal's reader thread appends
/// to the log asynchronously, so a log read straight after `wait_for` can be a line short.
fn wait_for_log(manager: &ContainerManager, workspace: &WorkspaceRef, name: &str, needle: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let log = manager.logs(workspace, name, None).unwrap_or_default();
        if log.contains(needle) || std::time::Instant::now() >= deadline {
            return log;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn a_container_that_asks_for_a_terminal_runs_on_a_pty_and_reads_its_stdin() {
    // `docker run -it` on the container's **own** process (not an exec): the container's stdin, stdout
    // and stderr are a pty of the container's own, the manager holds the master — so `docker logs` keeps
    // working — and what an attached client writes reaches the container's stdin.
    let (manager, store, root) = a_manager("run-tty");
    let image = an_image(&store, "run-tty");
    let workspace = a_workspace(&root);

    // `echo name=$(tty)` is the regression: the pty is allocated **after** the container's own `/dev/pts`
    // is mounted, so the slave is a name the container can resolve. Opening `/dev/ptmx` before that put
    // the pty in the host's devpts instance, and then `[ -t 0 ]` was true while `tty` answered *"not a
    // tty"* — measured with a real `docker run -it`.
    let mut request = a_request(
        "interactive",
        "if [ -t 0 ]; then echo tty=yes; else echo tty=no; fi; echo name=$(tty); stty size; read line; echo got=$line",
    );
    request.tty = true;
    request.stdin_open = true;
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "interactive").expect("the start");

    // The far end of the terminal is registered before `start` returns, so this is not a race.
    let handle = manager
        .stdio_input(&workspace, "interactive")
        .expect("the lookup")
        .expect("a terminal");
    {
        use std::io::Write as _;
        let mut guard = handle.lock().expect("the terminal");
        assert!(guard.tty, "the handle knows it is a terminal");
        guard.input.write_all(b"ping\n").expect("the input");
        guard.input.flush().expect("the flush");
    }

    let finished = manager
        .wait_for(&workspace, "interactive", Some(Duration::from_secs(60)))
        .expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "it ran on the pty to the end");

    // The manager read the terminal master into the log, which is what keeps `docker logs` working for a
    // tty container — and what the resized window reports.
    let log = wait_for_log(&manager, &workspace, "interactive", "got=ping");
    assert!(log.contains("tty=yes"), "the container's stdin is a terminal: {log}");
    assert!(
        log.contains("name=/dev/pts/"),
        "and the container can **name** it — a pty allocated outside its own devpts instance is a terminal \
         the container cannot resolve: {log}"
    );
    assert!(log.contains("24 80"), "and it has a default window: {log}");
    assert!(log.contains("got=ping"), "the attached bytes reached the container's stdin: {log}");
    assert!(
        manager.resize(&workspace, "interactive", 40, 100).is_ok(),
        "a resize of the finished container is still answered"
    );
}

#[test]
fn a_path_bind_is_real_and_a_read_only_one_refuses_the_write() {
    // The whole point of a path bind: the container works on the operator's **own** files. `-v ./shared:/shared`
    // resolves against the workspace root, the mount is a real bind, and a file the container writes is the
    // operator's file on the host — while `:ro` refuses the write (`specs/feature-sandboxed-containers.md` §7.3).
    let (manager, store, root) = a_manager("path-bind-live");
    let image = an_image(&store, "path-bind-live");
    let workspace = a_workspace(&root);
    std::fs::create_dir_all(workspace.root.join("shared")).expect("the bind source");
    std::fs::write(workspace.root.join("shared/from-host.txt"), b"the host's own bytes").expect("a file");

    let mut request = a_request(
        "binder",
        "cat /shared/from-host.txt; echo the-container-wrote-this > /shared/from-container.txt",
    );
    request.binds = vec![
        harness_docker_containers::spec::PathBind::checked(&workspace.root, "./shared", "/shared", false, false)
            .expect("a bind inside the workspace"),
    ];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "binder").expect("the start");
    let finished = manager
        .wait_for(&workspace, "binder", Some(Duration::from_secs(60)))
        .expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "it ran");
    let log = wait_for_log(&manager, &workspace, "binder", "the host's own bytes");
    assert!(log.contains("the host's own bytes"), "the container read the operator's file: {log}");
    assert_eq!(
        std::fs::read(workspace.root.join("shared/from-container.txt")).expect("the file the container wrote"),
        b"the-container-wrote-this\n",
        "and what it wrote is the operator's file, on the host"
    );

    // Read-only: the same mount with `:ro` refuses the write, and the container says so.
    let mut request = a_request(
        "readonly",
        "echo nope > /shared/not-allowed.txt || echo the-write-was-refused",
    );
    request.binds = vec![
        harness_docker_containers::spec::PathBind::checked(&workspace.root, "./shared", "/shared", true, false)
            .expect("a read-only bind"),
    ];
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "readonly").expect("the start");
    let finished = manager
        .wait_for(&workspace, "readonly", Some(Duration::from_secs(60)))
        .expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "it ran");
    let log = wait_for_log(&manager, &workspace, "readonly", "the-write-was-refused");
    assert!(log.contains("the-write-was-refused"), "a read-only bind refuses the write: {log}");
    assert!(
        !workspace.root.join("shared/not-allowed.txt").exists(),
        "and nothing was created in the operator's directory"
    );
}

#[test]
fn a_working_directory_that_is_not_there_is_created() {
    // Docker creates it: measured against a real dockerd, `docker run --rm -w /does/not/exist alpine pwd`
    // prints the path and exits 0. The harness used to answer
    // `cannot enter the container's working directory (No such file or directory)`, which is also what an
    // operator saw running an image whose metadata named a directory its layers never carried. The
    // directory is the container's own (it lands in the writable upper), and the sentence names the path
    // when it really cannot be used.
    let (manager, store, root) = a_manager("workdir-missing");
    let image = an_image(&store, "workdir-missing");
    let workspace = a_workspace(&root);

    let mut request = a_request("made", "pwd; test -d /made/by/the/harness && echo made-here");
    request.workdir = Some("/made/by/the/harness".to_string());
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "made").expect("the start");
    let finished = manager
        .wait_for(&workspace, "made", Some(Duration::from_secs(60)))
        .expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "it ran");
    let log = wait_for_log(&manager, &workspace, "made", "made-here");
    assert!(log.contains("/made/by/the/harness"), "it runs in the directory Docker would create: {log}");
    assert!(log.contains("made-here"), "which exists: {log}");
}

#[test]
fn a_container_that_asks_only_for_stdin_gets_a_pipe() {
    // `docker run -i` without `-t`: stdin is a pipe (so `[ -t 0 ]` is false) and the output still goes
    // straight to the log. The manager writes the attached client's bytes into the pipe's far end.
    let (manager, store, root) = a_manager("run-stdin");
    let image = an_image(&store, "run-stdin");
    let workspace = a_workspace(&root);

    let mut request = a_request(
        "piped",
        "if [ -t 0 ]; then echo tty=yes; else echo tty=no; fi; read line; echo got=$line",
    );
    request.stdin_open = true;
    manager.create(&workspace, &image, &request).expect("the create");
    manager.start(&workspace, "piped").expect("the start");

    let handle = manager
        .stdio_input(&workspace, "piped")
        .expect("the lookup")
        .expect("stdin");
    {
        use std::io::Write as _;
        let mut guard = handle.lock().expect("the stdin pipe");
        assert!(!guard.tty, "a pipe, not a terminal");
        guard.input.write_all(b"pong\n").expect("the input");
        guard.input.flush().expect("the flush");
    }

    let finished = manager.wait_for(&workspace, "piped", Some(Duration::from_secs(60))).expect("the wait");
    assert_eq!(finished.exit.map(|exit| exit.code), Some(0), "it ran to the end");
    let log = wait_for_log(&manager, &workspace, "piped", "got=pong");
    assert!(log.contains("tty=no"), "stdin without `-t` is a pipe, not a terminal: {log}");
    assert!(log.contains("got=pong"), "the attached bytes reached the container's stdin: {log}");
}
