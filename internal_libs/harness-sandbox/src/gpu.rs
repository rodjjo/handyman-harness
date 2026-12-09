//! Which GPU devices a workspace may see, and how the sandbox gives them to it.
//!
//! A session's `/dev` is a private tmpfs with a handful of harmless nodes bound into it
//! (`harness-sandbox-exec`), so by default **no GPU exists inside the sandbox at all**. A workspace
//! whose `gpu` switch is on gets a *class* of device nodes bound in as well — and that is the whole
//! boundary: not Landlock, which is allow-only, path-based and does not mediate `ioctl`, but the mount
//! tree the command is born into.
//!
//! Three classes exist, because they differ by orders of magnitude in privilege ([`GpuClass`]):
//!
//! * [`GpuClass::Render`] — the DRM **render** nodes (`/dev/dri/renderD*`). Render-only contexts,
//!   compute, VA-API; no DRM master, no modeset. This is the one that matters.
//! * [`GpuClass::Nvidia`] — the proprietary stack's nodes (`/dev/nvidiactl`, `/dev/nvidia<N>`,
//!   `/dev/nvidia-uvm`, `/dev/nvidia-uvm-tools`). CUDA and GL/Vulkan on NVIDIA, at the cost of a
//!   wider ioctl surface (`nvidiactl` is a multiplexer, not a render-scoped node). The
//!   `nvidia-modeset` node is deliberately **not** granted: nothing a session does needs it.
//! * [`GpuClass::Kfd`] — `/dev/kfd`, the ROCm compute queue. Useless without a render node.
//!
//! **`/dev/dri/card*` is never granted**, by any class: a card node can become DRM master and take
//! over the operator's display. That exclusion is the one thing this module must never grow a flag
//! for.

use std::path::{Path, PathBuf};

/// Where the device tree lives. Production is always `/dev`; the tests point the enumeration at a
/// fixture, which is why the functions here take the root rather than assuming it.
pub const DEV_ROOT: &str = "/dev";

/// One class of GPU device nodes a workspace may be granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GpuClass {
    /// DRM render nodes (`/dev/dri/renderD*`) — GPU compute and rendering, no modeset.
    Render,
    /// NVIDIA's proprietary nodes (`/dev/nvidia*`) — CUDA, and GL/Vulkan on that stack.
    Nvidia,
    /// AMD's ROCm compute queue (`/dev/kfd`).
    Kfd,
}

impl GpuClass {
    /// Every class, in the order they are reported.
    pub const ALL: [GpuClass; 3] = [GpuClass::Render, GpuClass::Nvidia, GpuClass::Kfd];

    /// The name used in configuration, in the API and in the log.
    pub fn as_str(self) -> &'static str {
        match self {
            GpuClass::Render => "render",
            GpuClass::Nvidia => "nvidia",
            GpuClass::Kfd => "kfd",
        }
    }

    /// Parse one class name (case-insensitive).
    pub fn parse(name: &str) -> Option<GpuClass> {
        match name.trim().to_ascii_lowercase().as_str() {
            "render" => Some(GpuClass::Render),
            "nvidia" => Some(GpuClass::Nvidia),
            "kfd" | "rocm" => Some(GpuClass::Kfd),
            _ => None,
        }
    }
}

/// Parse a class list: `"render,nvidia,kfd"`, `"all"`, or `"none"` (empty).
///
/// This is the **deployment ceiling**, not the workspace's switch: the switch is a boolean, and it
/// can only ever reach what this list allows. An unknown name is refused rather than ignored — a
/// typo in `--gpu-classes` that silently disabled the feature would look like a broken GPU.
pub fn parse_classes(raw: &str) -> Result<Vec<GpuClass>, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") {
        return Ok(Vec::new());
    }
    if raw.eq_ignore_ascii_case("all") {
        return Ok(GpuClass::ALL.to_vec());
    }
    let mut classes = Vec::new();
    for name in raw.split(',') {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let class = GpuClass::parse(name)
            .ok_or_else(|| format!("{name:?} is not a GPU class: use render, nvidia, kfd, all or none"))?;
        if !classes.contains(&class) {
            classes.push(class);
        }
    }
    classes.sort();
    Ok(classes)
}

/// The list as the wire spelling (`"render,nvidia"`), for the wrapper's argv and the API.
pub fn classes_to_flag(classes: &[GpuClass]) -> String {
    classes.iter().map(|class| class.as_str()).collect::<Vec<_>>().join(",")
}

/// Whether a device path is one this module will ever bind.
///
/// The card nodes are the exclusion that matters (`/dev/dri/card0` can take DRM master and modeset
/// the operator's display); it is enforced here as well as in the enumeration below so that no
/// caller — including a future one — can bind a card node by naming it.
pub fn is_grantable(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let parent = path.parent().and_then(|parent| parent.file_name()).and_then(|name| name.to_str());
    match parent {
        Some("dri") => name.starts_with("renderD") || name == "by-path",
        // NVIDIA's nodes, minus `nvidia-modeset` (that one is for KMS, which a session must not do).
        _ => {
            (name == "nvidiactl" || name == "nvidia-uvm" || name == "nvidia-uvm-tools" || is_numbered_nvidia(name))
                || name == "kfd"
        }
    }
}

/// Whether `path` is a device this module may bind: a **character device**, which is what every
/// entry in `/dev` is, or a regular file standing in for one in the tests' fixture device tree.
///
/// `Path::is_file()` is regular files only, and it is what this used to filter with — so on a real
/// host (`/dev/nvidia0` is `c 195,0`) every GPU node was silently excluded and a workspace with the
/// GPU switch on got an empty `/dev`, while the fixture tests passed because their "devices" *are*
/// regular files. A directory is never a device here; the one directory this module binds,
/// `/dev/dri/by-path`, is handled by its own `is_dir()` check.
fn is_device_node(path: &Path) -> bool {
    // `is_char_device` lives on the unix extension trait; a regular file is accepted so the tests'
    // fixture device trees (plain files) keep working.
    use std::os::unix::fs::FileTypeExt as _;
    std::fs::metadata(path)
        .map(|metadata| {
            let kind = metadata.file_type();
            kind.is_char_device() || kind.is_file()
        })
        .unwrap_or(false)
}

/// `/dev/nvidia0`, `/dev/nvidia12`, … but not `/dev/nvidiactl`/`/dev/nvidia-uvm`.
fn is_numbered_nvidia(name: &str) -> bool {
    name.strip_prefix("nvidia")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|character| character.is_ascii_digit()))
}

/// The device paths these classes name **that exist** under `dev_root`, in a stable order.
///
/// `/dev/dri` is enumerated (there may be several render nodes, and their numbers are the kernel's
/// business); the rest are fixed names. `/dev/dri/by-path` is included when at least one render node
/// is: it is the directory of udev symlinks a library scans first.
pub fn candidate_devices(dev_root: &Path, classes: &[GpuClass]) -> Vec<PathBuf> {
    let mut devices = Vec::new();
    if classes.contains(&GpuClass::Render) {
        let dri = dev_root.join("dri");
        let mut render_nodes: Vec<PathBuf> = std::fs::read_dir(&dri)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| is_grantable(path) && is_device_node(path))
                    .collect()
            })
            .unwrap_or_default();
        render_nodes.sort();
        let has_render = !render_nodes.is_empty();
        devices.extend(render_nodes);
        if has_render {
            let by_path = dri.join("by-path");
            if by_path.is_dir() {
                devices.push(by_path);
            }
        }
    }
    if classes.contains(&GpuClass::Nvidia) {
        // Enumerate the directory so `/dev/nvidia0` and `/dev/nvidia1` are both found, and pick up
        // the fixed names from the same listing (they are all in `/dev`).
        for name in ["nvidiactl", "nvidia-uvm", "nvidia-uvm-tools"] {
            let path = dev_root.join(name);
            if is_device_node(&path) {
                devices.push(path);
            }
        }
        if let Ok(entries) = std::fs::read_dir(dev_root) {
            let mut numbered: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| is_numbered_nvidia(path.file_name().and_then(|name| name.to_str()).unwrap_or("")))
                .filter(|path| is_device_node(path))
                .collect();
            numbered.sort();
            devices.extend(numbered);
        }
    }
    if classes.contains(&GpuClass::Kfd) {
        let path = dev_root.join("kfd");
        if is_device_node(&path) {
            devices.push(path);
        }
    }
    devices.dedup();
    devices
}

/// The subset of [`candidate_devices`] the harness's own user can actually open **read-write**, which
/// is how every GPU library opens a device (`O_RDWR`).
///
/// This is the check that turns "the device exists" into "a session will get it": if the harness's
/// user is not in the driver's `render`/`video` group, the bind would succeed and the command's
/// `open()` would fail with `EACCES`. Doing it here means the status can say which of the two it is.
pub fn openable_devices(dev_root: &Path, classes: &[GpuClass]) -> Vec<PathBuf> {
    candidate_devices(dev_root, classes)
        .into_iter()
        .filter(|path| {
            std::fs::OpenOptions::new().read(true).write(true).open(path).is_ok()
        })
        .collect()
}

/// The sentence for a workspace whose GPU switch is on but which will get nothing — or `None` when
/// there is something to grant.
///
/// `ceiling` is the deployment's class list and `workspace_enabled` the workspace's switch, so the
/// caller does not have to decide which of the two is the interesting reason.
pub fn unavailable_reason(dev_root: &Path, ceiling: &[GpuClass], workspace_enabled: bool) -> Option<String> {
    if !workspace_enabled {
        return Some("this workspace's GPU access is switched off".to_string());
    }
    if ceiling.is_empty() {
        return Some("this harness was started with GPU classes disabled (--gpu-classes none)".to_string());
    }
    if candidate_devices(dev_root, ceiling).is_empty() {
        return Some(format!(
            "no GPU device ({}) was found under {}",
            classes_to_flag(ceiling),
            dev_root.display(),
        ));
    }
    if openable_devices(dev_root, ceiling).is_empty() {
        return Some(format!(
            "the GPU devices under {} exist but the harness's user cannot open them read-write: it needs the \
             driver's group (usually `render`, sometimes `video`)",
            dev_root.display(),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device tree to enumerate. `files` names what to create, so a test can build a host with one
    /// render node — or none at all.
    ///
    /// These are **regular files**, and that is a limitation with history: `/dev` holds character
    /// devices, `mknod` is not permitted to an unprivileged test, and an enumeration that filtered
    /// with `Path::is_file()` therefore passed here while binding nothing at all on a real host (the
    /// operator's report). [`a_real_device_node_is_enumerated_even_though_it_is_not_a_regular_file`]
    /// covers what this cannot.
    fn fixture_with(name: &str, files: &[&str]) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../temp/harness-sandbox-gpu")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture");
        for file in files {
            let path = dir.join(file);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture dir");
            }
            std::fs::write(path, b"").expect("fixture file");
        }
        dir
    }

    /// The usual host: two render nodes, a card node that must never be bound, NVIDIA's nodes, kfd.
    fn fixture(name: &str) -> PathBuf {
        fixture_with(
            name,
            &[
                "dri/renderD128",
                "dri/renderD129",
                "dri/card0",
                "dri/by-path/renderD128",
                "nvidiactl",
                "nvidia0",
                "nvidia-uvm",
                "kfd",
            ],
        )
    }

    #[test]
    fn the_classes_parse_and_a_typo_is_refused() {
        assert_eq!(parse_classes("").unwrap(), Vec::new());
        assert_eq!(parse_classes("none").unwrap(), Vec::new());
        assert_eq!(parse_classes("no").unwrap_err().contains("not a GPU class"), true);
        assert_eq!(
            parse_classes("render,nvidia,kfd").unwrap(),
            vec![GpuClass::Render, GpuClass::Nvidia, GpuClass::Kfd],
        );
        assert_eq!(parse_classes("all").unwrap(), GpuClass::ALL.to_vec());
        assert_eq!(parse_classes("RENDER").unwrap(), vec![GpuClass::Render]);
        assert_eq!(parse_classes("rocm").unwrap(), vec![GpuClass::Kfd], "an alias for kfd");
        assert_eq!(parse_classes("render,render").unwrap(), vec![GpuClass::Render], "deduplicated");
        assert!(parse_classes("cuda").is_err(), "an unknown class is refused, not ignored");
        assert_eq!(classes_to_flag(&[GpuClass::Render, GpuClass::Kfd]), "render,kfd");
    }

    #[test]
    fn the_render_class_never_gives_a_card_node() {
        // The exclusion the whole feature rests on: a card node can take DRM master.
        let root = fixture("no-card");
        let devices = candidate_devices(&root, &[GpuClass::Render]);
        assert!(devices.iter().any(|path| path.ends_with("dri/renderD128")), "{devices:?}");
        assert!(devices.iter().any(|path| path.ends_with("dri/renderD129")), "{devices:?}");
        assert!(
            !devices
                .iter()
                .any(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("card"))),
            "no card node may ever be bound: {devices:?}",
        );
        assert!(!is_grantable(&root.join("dri/card0")), "and the predicate agrees");
        assert!(!is_grantable(Path::new("/dev/dri/card1")));
        // …even if a caller asks for it by name.
        assert!(is_grantable(Path::new("/dev/dri/renderD128")));
        assert!(is_grantable(Path::new("/dev/nvidia0")));
        assert!(is_grantable(Path::new("/dev/kfd")));
        assert!(!is_grantable(Path::new("/dev/nvidia-modeset")), "KMS is not a session's business");
    }

    #[test]
    fn each_class_binds_only_its_own_devices() {
        let root = fixture("classes");
        let render = candidate_devices(&root, &[GpuClass::Render]);
        assert!(render.iter().all(|path| path.to_string_lossy().contains("dri")), "{render:?}");
        assert!(render.iter().any(|path| path.ends_with("dri/by-path")), "the udev symlink dir comes with it");

        let nvidia = candidate_devices(&root, &[GpuClass::Nvidia]);
        let names: Vec<String> = nvidia.iter().map(|path| path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert!(names.contains(&"nvidiactl".to_string()), "{names:?}");
        assert!(names.contains(&"nvidia0".to_string()), "{names:?}");
        assert!(names.contains(&"nvidia-uvm".to_string()), "{names:?}");
        assert!(!names.iter().any(|name| name.contains("modeset")), "{names:?}");

        assert_eq!(
            candidate_devices(&root, &[GpuClass::Kfd]),
            vec![root.join("kfd")],
        );
        assert!(candidate_devices(&root, &[]).is_empty(), "no classes, no devices");
    }

    #[test]
    fn an_empty_host_reports_why_rather_than_failing() {
        // The host this repository is developed on has no /dev/dri and no /dev/nvidia*: the switch
        // must still be usable, and what an operator sees has to say which case they are in.
        let empty = fixture_with("empty-host", &[]);
        let reason = unavailable_reason(&empty, &GpuClass::ALL, true).expect("a reason");
        assert!(reason.contains("no GPU device"), "{reason}");
        assert!(reason.contains("render,nvidia,kfd"), "the classes it looked for: {reason}");
        assert!(unavailable_reason(&empty, &GpuClass::ALL, false).unwrap().contains("switched off"));
        assert!(unavailable_reason(&empty, &[], true).unwrap().contains("--gpu-classes none"));

        // With the fixture's devices present and readable, there is nothing to explain.
        let root = fixture("has-devices");
        assert_eq!(unavailable_reason(&root, &GpuClass::ALL, true), None);
        assert!(!openable_devices(&root, &GpuClass::ALL).is_empty());
    }

    #[test]
    fn a_device_the_harness_cannot_open_is_reported_as_a_permission_problem() {
        use std::os::unix::fs::PermissionsExt as _;
        // One node, so "the device is there but unreadable" is the only possible verdict.
        let root = fixture_with("not-openable", &["dri/renderD128"]);
        let node = root.join("dri/renderD128");
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let reason = unavailable_reason(&root, &[GpuClass::Render], true).expect("a reason");
        assert!(reason.contains("cannot open"), "{reason}");
        assert!(reason.contains("render"), "the sentence names the group: {reason}");
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o644)).ok();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The operator's report, at the enumeration level: a workspace with the GPU switch on saw **no**
    /// `/dev/nvidia*` in its sandbox. The cause was `Path::is_file()` — regular files only — while
    /// every entry in `/dev` is a character device, so the fixture above (plain files) stayed green
    /// and the real host bound nothing. This one enumerates the host's own tree, and skips where
    /// there is no GPU to find.
    #[test]
    fn a_real_device_node_is_enumerated_even_though_it_is_not_a_regular_file() {
        use std::os::unix::fs::FileTypeExt as _;
        let dev = Path::new(DEV_ROOT);
        let present = |path: &Path| path.exists();
        let render_nodes: Vec<PathBuf> = std::fs::read_dir(dev.join("dri"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with("renderD"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let nvidia_nodes: Vec<PathBuf> = ["nvidiactl", "nvidia-uvm", "nvidia-uvm-tools", "nvidia0"]
            .iter()
            .map(|name| dev.join(name))
            .filter(|path| present(path))
            .collect();
        if render_nodes.is_empty() && nvidia_nodes.is_empty() {
            eprintln!("skipping: this host has no GPU device nodes");
            return;
        }
        let found = candidate_devices(dev, &GpuClass::ALL);
        assert!(!found.is_empty(), "the host has GPU nodes, so the enumeration must find them");
        for path in found.iter() {
            let kind = std::fs::metadata(path).expect("a candidate exists").file_type();
            // The one directory the enumeration binds on purpose is `/dev/dri/by-path` (the udev
            // symlinks a library scans first); everything else must be a device.
            let by_path = path.file_name().and_then(|name| name.to_str()) == Some("by-path");
            assert!(kind.is_char_device() || by_path, "{path:?} is neither a device nor by-path");
        }
        for path in render_nodes.iter().chain(nvidia_nodes.iter()) {
            assert!(found.contains(path), "{path:?} must be a candidate: {found:?}");
        }
        assert!(
            found.iter().all(|path| !path.to_string_lossy().contains("card")),
            "a card node is never a candidate: {found:?}"
        );
    }
}
