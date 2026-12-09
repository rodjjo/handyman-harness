//! The container's **bundle**: laying out its tree, writing and reading its OCI spec, creating and
//! removing its volumes, and the id and name it is known by.
//!
//! These are free functions rather than methods: a bundle can be laid out and cleaned up without a
//! manager in hand, and the layout is a fact about the directory rather than about the deployment.

use super::*;

/// Delete a container's tree, whatever the kernel left in it.
///
/// A plain `remove_dir_all` is not enough, and the reason is worth writing down: **overlayfs creates its
/// work directory with mode 0**, so a bundle whose overlay has been mounted contains a path nobody (not
/// even its owner) may traverse, and the removal fails with `EACCES`. That matters most for the
/// **start-up** sweep, whose whole job is to clear what a `kill -9` left behind. The owner may always
/// `chmod` its own directories, so the removal is retried once with the tree opened up — and only the
/// permission case is retried: a real failure still surfaces.
pub(crate) fn remove_tree(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(first) => {
            open_up(path);
            match std::fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!("cannot remove '{}': {err} (the first attempt said: {first})", path.display())),
            }
        }
    }
}

/// Make a tree traversable and writable by its owner, deepest first, without following symlinks.
pub(crate) fn open_up(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.is_dir() {
            // Before the listing: a directory the kernel made mode 0 cannot be read otherwise.
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    open_up(&entry.path());
                }
            }
        } else if metadata.is_file() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// A container name has to be a DNS label, because it *is* one inside the workspace: it is what the
/// relay resolves as `ctr-<name>` (§5).
pub fn normalize_name(value: &str) -> Result<String, String> {
    let name = value.trim();
    if name.is_empty() {
        return Err("a container needs a name".to_string());
    }
    if name.len() > 63 {
        return Err(format!("'{name}' is too long for a container name (63 characters at most)"));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!("'{name}' is not a valid container name (letters, digits, '-', '_', '.')"));
    }
    if name.starts_with(['-', '.', '_']) {
        return Err(format!("'{name}' cannot start with '{}'", &name[..1]));
    }
    Ok(name.to_string())
}

/// A 64-hex id, which is what the Docker API's clients expect to be able to abbreviate.
pub(crate) fn new_id() -> String {
    let first = uuid::Uuid::new_v4().simple().to_string();
    let second = uuid::Uuid::new_v4().simple().to_string();
    format!("{first}{second}")
}

/// Lay out a container's bundle: the mount points, the log sink, and the files the container reads
/// instead of the host's.
pub(crate) fn lay_out_bundle(plan: &Plan, name: &str, gateway: Option<&str>) -> Result<(), String> {
    for directory in [&plan.bundle, &plan.rootfs, &plan.upper, &plan.work] {
        std::fs::create_dir_all(directory).map_err(|err| format!("cannot create '{}': {err}", directory.display()))?;
    }
    std::fs::File::create(&plan.log).map_err(|err| format!("cannot create '{}': {err}", plan.log.display()))?;
    std::fs::write(plan.bundle.join("hostname"), format!("{name}\n"))
        .map_err(|err| format!("cannot write the container's hostname: {err}"))?;
    std::fs::write(plan.bundle.join("hosts"), format!("127.0.0.1\tlocalhost\n::1\tlocalhost\n127.0.1.1\t{name}\n"))
        .map_err(|err| format!("cannot write the container's hosts file: {err}"))?;
    // The container's resolver. §5's network **has** landed, so a container is a peer on the relay and the
    // gateway is its resolver: the relay answers a peer's own name (`ctr-web`) and proxies every other
    // query to the host's resolver, and it NATs the traffic that follows. Copying the deployment's own
    // file was the old behaviour, and it left a **networked** container unable to resolve anything at all
    // — this host's resolver is systemd-resolved's stub at `127.0.0.53`, which inside the container is the
    // container's own loopback. Measured with the operator's own Dockerfile: `apt-get update` exited 100,
    // and `getent hosts archive.ubuntu.com` found nothing while the route through `tap0` was right there.
    let resolv = match gateway {
        Some(gateway) => format!("nameserver {gateway}\noptions edns0 trust-ad\n"),
        None => std::fs::read_to_string("/etc/resolv.conf")
            .unwrap_or_else(|_| "nameserver 127.0.0.53\n".to_string()),
    };
    std::fs::write(plan.bundle.join("resolv.conf"), resolv)
        .map_err(|err| format!("cannot write the container's resolver: {err}"))?;
    Ok(())
}

/// Write the OCI document and our plan into the bundle — the two files the runtime reads.
pub(crate) fn write_spec(spec: &ContainerSpec) -> Result<(), String> {
    let config = serde_json::to_string_pretty(&spec.oci).map_err(|err| format!("cannot serialize the OCI spec: {err}"))?;
    std::fs::write(spec.plan.bundle.join("config.json"), config)
        .map_err(|err| format!("cannot write the container's config.json: {err}"))?;
    let plan = serde_yaml::to_string(&spec.plan).map_err(|err| format!("cannot serialize the plan: {err}"))?;
    std::fs::write(spec.plan.bundle.join("plan.yml"), plan)
        .map_err(|err| format!("cannot write the container's plan.yml: {err}"))
}

/// Read a container's spec back from its bundle: what the runtime half works from.
pub fn load_spec(bundle: &Path) -> Result<ContainerSpec, String> {
    let config = std::fs::read_to_string(bundle.join("config.json"))
        .map_err(|err| format!("cannot read '{}': {err}", bundle.join("config.json").display()))?;
    let oci: serde_json::Value =
        serde_json::from_str(&config).map_err(|err| format!("'{}' is not valid JSON: {err}", bundle.join("config.json").display()))?;
    let plan_text = std::fs::read_to_string(bundle.join("plan.yml"))
        .map_err(|err| format!("cannot read '{}': {err}", bundle.join("plan.yml").display()))?;
    let plan: Plan = serde_yaml::from_str(&plan_text).map_err(|err| format!("'{}' is not a valid plan: {err}", bundle.join("plan.yml").display()))?;
    Ok(ContainerSpec { oci, plan })
}

/// Create a named volume under the workspace, copying the image's own directory into it when it is empty
/// and the caller asked (`docker run -v name:/path`).
pub(crate) fn create_volume(workspace: &Path, volume: &crate::spec::VolumeMount, image_tree: &Path) -> Result<(), String> {
    // The name is validated **here** as well as at the door it came through: `root.join(name)` with a name
    // like `../../etc` would make a directory outside the workspace, and this function is the last place
    // that can see both the name and the root.
    super::volumes::validate_volume_name(&volume.name)?;
    let root = crate::spec::volume_root(workspace);
    let path = root.join(&volume.name);
    let existed = path.is_dir();
    std::fs::create_dir_all(&path).map_err(|err| format!("cannot create the volume '{}': {err}", path.display()))?;
    if !existed && volume.copy_image_contents {
        let from = image_tree.join(volume.path.trim_start_matches('/'));
        if from.is_dir() {
            copy_contents(&from, &path)?;
        }
    }
    Ok(())
}

/// Make a path bind's source exist, as Docker does for a `-v` host path that is not there yet.
///
/// The path was canonicalised and checked against the workspace when its [`crate::spec::PathBind`] was
/// built — the reserved admin workspace is the one caller that may go anywhere — so this only creates the
/// directories. A source that **is** there is left exactly as it is: a file bind is mounted as the file it
/// is, not replaced by a directory.
pub(crate) fn create_bind_source(bind: &crate::spec::PathBind) -> Result<(), String> {
    let source = bind.source();
    if source.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(source)
        .map_err(|err| format!("cannot create the bind source '{}': {err}", source.display()))
}

/// Remove a named volume (only ever because the caller asked for it).
pub(crate) fn remove_volume(root: &Path, name: &str) -> Result<(), String> {
    let path = root.join(name);
    match std::fs::remove_dir_all(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot remove the volume '{}': {err}", path.display())),
    }
}

/// Copy a directory's contents (not the directory itself) — what an empty volume inherits from the
/// image.
pub(crate) fn copy_contents(from: &Path, into: &Path) -> Result<(), String> {
    for entry in std::fs::read_dir(from).map_err(|err| format!("cannot read '{}': {err}", from.display()))? {
        let entry = entry.map_err(|err| format!("cannot read '{}': {err}", from.display()))?;
        let target = into.join(entry.file_name());
        let kind = entry.file_type().map_err(|err| format!("cannot look at '{}': {err}", entry.path().display()))?;
        if kind.is_dir() {
            std::fs::create_dir_all(&target).map_err(|err| format!("cannot create '{}': {err}", target.display()))?;
            copy_contents(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)
                .map_err(|err| format!("cannot copy into '{}': {err}", target.display()))?;
        }
        // A symlink or a device inside an image is not copied into a volume: the volume is the
        // operator's data, and an image's links are the image's.
    }
    Ok(())
}

/// The labels and annotations a `docker inspect` answers with, gathered from the OCI document.
pub fn annotations(spec: &ContainerSpec) -> BTreeMap<String, String> {
    spec.oci["annotations"]
        .as_object()
        .map(|annotations| {
            annotations
                .iter()
                .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
                .collect()
        })
        .unwrap_or_default()
}
