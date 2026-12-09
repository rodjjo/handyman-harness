//! The root filesystem: the overlay, every mount the OCI document names, and the pivot.
//!
//! Child of the `harness-container-exec` binary; the invariants each `unsafe` call
//! depends on are documented beside it.

/// Set this helper process's root to the container's root descriptor (which was opened before `setns`).
#[cfg(target_os = "linux")]
pub(crate) fn chroot_to(root: &std::fs::File) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;
    if unsafe { libc::fchdir(root.as_raw_fd()) } != 0 {
        return Err(format!(
            "cannot enter the container's root ({})",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::chroot(std::ffi::CString::new(".").expect("a literal").as_ptr()) } != 0 {
        return Err(format!(
            "cannot make the container's root the root ({})",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::chdir(std::ffi::CString::new("/").expect("a literal").as_ptr()) } != 0 {
        return Err(format!(
            "cannot enter '/' inside the container ({})",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// One mount from the OCI document.
#[cfg(target_os = "linux")]
pub(crate) struct Mount {
    pub(crate) source: String,
    pub(crate) destination: String,
    kind: String,
    options: Vec<String>,
}

#[cfg(target_os = "linux")]
impl Mount {
    pub(crate) fn from_oci(value: &serde_json::Value) -> Option<Mount> {
        Some(Mount {
            source: value["source"].as_str().unwrap_or_default().to_string(),
            destination: value["destination"].as_str()?.to_string(),
            kind: value["type"].as_str().unwrap_or_default().to_string(),
            options: value["options"]
                .as_array()
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| option.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// Make a mount's destination exist, as the kind of thing the source is: a file bind needs a file
/// (a minimal image often has no `/etc/resolv.conf`).
#[cfg(target_os = "linux")]
pub(crate) fn prepare_destination(target: &std::path::Path, source: &str) -> Result<(), String> {
    let source_is_file = std::fs::metadata(source)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
    }
    if source_is_file {
        if !target.exists() {
            std::fs::File::create(target)
                .map_err(|err| format!("cannot create '{}': {err}", target.display()))?;
        }
    } else {
        std::fs::create_dir_all(target)
            .map_err(|err| format!("cannot create '{}': {err}", target.display()))?;
    }
    Ok(())
}

/// Mount one entry of the document.
#[cfg(target_os = "linux")]
pub(crate) fn mount_one(entry: &Mount, target: &std::path::Path) -> Result<(), String> {
    let recursive = entry.options.iter().any(|option| option == "rbind");
    let read_only = entry.options.iter().any(|option| option == "ro");
    if entry.kind == "bind" || recursive {
        let flags = if recursive {
            libc::MS_BIND | libc::MS_REC
        } else {
            libc::MS_BIND
        };
        mount_raw(
            Some(&entry.source),
            &target.to_string_lossy(),
            Some("bind"),
            flags,
            None,
        )?;
        if read_only {
            // A bind's read-only flag only takes effect on a remount, which is why this is a second call.
            mount_raw(
                None,
                &target.to_string_lossy(),
                None,
                libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                None,
            )?;
        }
        return Ok(());
    }
    let mut flags = 0;
    for option in &entry.options {
        match option.as_str() {
            "nosuid" => flags |= libc::MS_NOSUID,
            "nodev" => flags |= libc::MS_NODEV,
            "noexec" => flags |= libc::MS_NOEXEC,
            "ro" => flags |= libc::MS_RDONLY,
            _ => {}
        }
    }
    // `mode=`/`size=` and friends are data, not flags, and are passed through as they came.
    let data = entry
        .options
        .iter()
        .filter(|option| option.contains('='))
        .cloned()
        .collect::<Vec<_>>()
        .join(",");
    let kind = if entry.kind.is_empty() {
        entry.source.as_str()
    } else {
        entry.kind.as_str()
    };
    mount_raw(
        Some(&entry.source),
        &target.to_string_lossy(),
        Some(kind),
        flags,
        if data.is_empty() { None } else { Some(&data) },
    )
}

/// The standard device nodes, in a `/dev` that is a tmpfs of the container's own.
///
/// They are **bound from the host**, not created here, and that is a measured property of the kernel
/// rather than a shortcut: `mknod` of a character device is checked with `capable(CAP_MKNOD)`, which
/// asks the **initial** user namespace — so no rootless container can make a device node on any
/// filesystem, however the tmpfs it sits on was mounted. Mounting the host's own `/dev/null` (mode 666)
/// over the target is what every rootless runtime does instead, and it gives the container the same
/// file. A host without one skips it rather than failing the container.
#[cfg(target_os = "linux")]
pub(crate) fn populate_dev(dev: &std::path::Path) -> Result<(), String> {
    for name in ["null", "zero", "full", "random", "urandom", "tty"] {
        let source = format!("/dev/{name}");
        if !std::path::Path::new(&source).exists() {
            continue;
        }
        let target = dev.join(name);
        // A bind mount over a file needs the file to exist: an empty placeholder is what it lands on.
        std::fs::File::create(&target)
            .map_err(|err| format!("cannot create '{}': {err}", target.display()))?;
        mount_raw(
            Some(&source),
            &target.to_string_lossy(),
            Some("bind"),
            libc::MS_BIND,
            None,
        )?;
    }
    for (link, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
        ("ptmx", "pts/ptmx"),
    ] {
        let path = dev.join(link);
        if path.symlink_metadata().is_ok() {
            continue;
        }
        std::os::unix::fs::symlink(target, &path)
            .map_err(|err| format!("cannot create '{}': {err}", path.display()))?;
    }
    Ok(())
}

/// `mount(2)`, with the strings as the kernel wants them.
#[cfg(target_os = "linux")]
pub(crate) fn mount_raw(
    source: Option<&str>,
    target: &str,
    kind: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> Result<(), String> {
    let source = source.map(|source| std::ffi::CString::new(source).unwrap_or_default());
    let target =
        std::ffi::CString::new(target).map_err(|_| "a mount path has a NUL in it".to_string())?;
    let kind = kind.map(|kind| std::ffi::CString::new(kind).unwrap_or_default());
    let data = data.map(|data| std::ffi::CString::new(data).unwrap_or_default());
    let result = unsafe {
        libc::mount(
            source
                .as_ref()
                .map(|source| source.as_ptr())
                .unwrap_or(std::ptr::null()),
            target.as_ptr(),
            kind.as_ref()
                .map(|kind| kind.as_ptr())
                .unwrap_or(std::ptr::null()),
            flags,
            data.as_ref()
                .map(|data| data.as_ptr())
                .unwrap_or(std::ptr::null())
                .cast(),
        )
    };
    if result != 0 {
        return Err(format!(
            "cannot mount on '{}' ({})",
            target.to_string_lossy(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}
