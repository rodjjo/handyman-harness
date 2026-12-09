//! The user namespace: its mapping, the parent that writes it, and the subuid/subgid math.
//!
//! Child of the `harness-container-exec` binary; the invariants each `unsafe` call
//! depends on are documented beside it.

use super::*;

/// `unshare(CLONE_NEWUSER)`, with the 24.04 reason spelled out.
#[cfg(target_os = "linux")]
/// The parent half of a **uid range**: unshare in a child, write the child's map, answer its status.
///
/// The child is this same binary re-executed with [`INSIDE_USERNS_ARG`], and it unshares the user
/// namespace in its `pre_exec` — so by the time it runs, its namespace exists and only the map is missing.
/// The map is the two lines the single mapping has always had (`0` inside is the operator outside, so a
/// container's root is the operator's own file on the host) plus the operator's subuid block for
/// `1..=range`, which is what makes `chown 1000` and a `USER app` image representable. Readiness is a
/// comparison of `/proc/<child>/ns/user` with our own: it needs no file the child could not write before
/// having an id.
#[cfg(target_os = "linux")]
pub(crate) fn supervise_the_mapped_child(
    spec: &harness_docker_containers::ContainerSpec,
    uid: u32,
    gid: u32,
    name: Option<&str>,
) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let plan = &spec.plan;
    let binary = std::env::current_exe()
        .map_err(|err| format!("cannot find this helper's own binary: {err}"))?;
    let binary_c = CString::new(binary.as_os_str().as_bytes())
        .map_err(|_| "this helper's binary path contains a NUL byte".to_string())?;
    let mut child_args = vec![binary_c.clone()];
    for arg in std::env::args_os().skip(1) {
        child_args.push(
            CString::new(arg.as_os_str().as_bytes())
                .map_err(|_| "an argument to this helper contains a NUL byte".to_string())?,
        );
    }
    child_args.push(CString::new(INSIDE_USERNS_ARG).expect("the internal flag has no NUL"));
    let mut argv: Vec<*const libc::c_char> = child_args.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(std::ptr::null());

    // The child must not exec until both maps are written: executing with an empty map drops its root
    // capabilities, even though the mapping is added moments later. Two pipes make that boundary explicit.
    let mut ready = [0; 2];
    let mut mapped = [0; 2];
    if unsafe { libc::pipe(ready.as_mut_ptr()) } != 0 {
        return Err(format!(
            "cannot create the user-namespace readiness pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::pipe(mapped.as_mut_ptr()) } != 0 {
        unsafe {
            libc::close(ready[0]);
            libc::close(ready[1]);
        }
        return Err(format!(
            "cannot create the user-namespace mapping pipe: {}",
            std::io::Error::last_os_error()
        ));
    }

    let child = unsafe { libc::fork() };
    if child < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(ready[0]);
            libc::close(ready[1]);
            libc::close(mapped[0]);
            libc::close(mapped[1]);
        }
        return Err(format!(
            "cannot fork the process that becomes the container: {err}"
        ));
    }
    if child == 0 {
        unsafe {
            libc::close(ready[0]);
            libc::close(mapped[1]);
        }
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            let code = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EPERM)
                .clamp(0, u8::MAX as i32) as u8;
            let report = [b'E', code];
            let _ = unsafe { libc::write(ready[1], report.as_ptr().cast(), report.len()) };
            unsafe { libc::_exit(RUNTIME_FAILURE) };
        }
        // `unshare` clears dumpability on this host; the setuid mapper must be able to inspect the child.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
        if unsafe { libc::write(ready[1], b"R".as_ptr().cast(), 1) } != 1 {
            unsafe { libc::_exit(RUNTIME_FAILURE) };
        }
        unsafe { libc::close(ready[1]) };
        let mut release = 0u8;
        loop {
            let read = unsafe { libc::read(mapped[0], (&mut release as *mut u8).cast(), 1) };
            if read == 1
                || (read < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted)
            {
                if read == 1 {
                    break;
                }
                continue;
            }
            unsafe { libc::_exit(RUNTIME_FAILURE) };
        }
        unsafe { libc::close(mapped[0]) };
        if release != b'M' {
            unsafe { libc::_exit(RUNTIME_FAILURE) };
        }
        unsafe { libc::execv(binary_c.as_ptr(), argv.as_ptr()) };
        unsafe { libc::_exit(RUNTIME_FAILURE) };
    }

    unsafe {
        libc::close(ready[1]);
        libc::close(mapped[0]);
    }
    let mut signal = 0u8;
    let ready_read = loop {
        let read = unsafe { libc::read(ready[0], (&mut signal as *mut u8).cast(), 1) };
        if read == 1 {
            break true;
        }
        if read == 0
            || (read < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted)
        {
            break false;
        }
    };
    let namespace_error = if ready_read && signal == b'E' {
        let mut code = 0u8;
        if unsafe { libc::read(ready[0], (&mut code as *mut u8).cast(), 1) } == 1 {
            Some(std::io::Error::from_raw_os_error(code as i32))
        } else {
            None
        }
    } else {
        None
    };
    unsafe { libc::close(ready[0]) };
    if !ready_read || signal != b'R' {
        unsafe {
            libc::close(mapped[1]);
        }
        let mut status = 0;
        unsafe { libc::waitpid(child, &mut status, 0) };
        return Err(format!(
            "cannot create the container's user namespace ({})",
            namespace_error
                .map(|err| err.to_string())
                .unwrap_or_else(|| "the child exited before it could create one".to_string())
        ));
    }

    // Resolve and write both maps while the child is stopped at its map wait. Any refusal kills and reaps
    // that child, so a failed create cannot leave a hidden helper around for ten seconds.
    let map_result = (|| {
        let name = name.map(str::to_string).unwrap_or_else(|| uid.to_string());
        let (subuid_start, subuid_count) = subid_range("/etc/subuid", &name, uid)?;
        let (subgid_start, subgid_count) = subid_range("/etc/subgid", &name, gid)?;
        let range = available_range(plan.uid_range, subuid_count, subgid_count, &name)?;
        let pid = child.to_string();
        let one = "1".to_string();
        let uid_text = uid.to_string();
        let gid_text = gid.to_string();
        let range_text = range.to_string();
        let subuid_text = subuid_start.to_string();
        let subgid_text = subgid_start.to_string();
        map_tool(
            "newuidmap",
            &[&pid, "0", &uid_text, &one, "1", &subuid_text, &range_text],
        )?;
        map_tool(
            "newgidmap",
            &[&pid, "0", &gid_text, &one, "1", &subgid_text, &range_text],
        )?;
        harness_log_line(format!(
            "mapped uid 0 to the operator and uid 1..={range} from the operator's subuid block (starting at {subuid_start})"
        ));
        Ok::<(), String>(())
    })();
    if let Err(err) = map_result {
        unsafe {
            libc::close(mapped[1]);
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
        return Err(err);
    }
    let released = unsafe { libc::write(mapped[1], b"M".as_ptr().cast(), 1) } == 1;
    unsafe { libc::close(mapped[1]) };
    if !released {
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
        return Err(format!(
            "cannot release the mapped container process: {}",
            std::io::Error::last_os_error()
        ));
    }

    // The manager reads a container's end from **this** process, so its exit status is the child's.
    let mut status: libc::c_int = 0;
    if unsafe { libc::waitpid(child, &mut status, 0) } < 0 {
        return Err(format!(
            "cannot wait for the process that becomes the container: {}",
            std::io::Error::last_os_error()
        ));
    }
    std::process::exit(exit_code(status));
}

/// The child half: wait until this process's own id map is there. The parent writes it as soon as this
/// process's namespace exists, and nothing that needs an id may run before it has landed.
#[cfg(target_os = "linux")]
pub(crate) fn wait_for_the_map() -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let has_two_ranges = |path: &str| {
            std::fs::read_to_string(path)
                .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count() >= 2)
                .unwrap_or(false)
        };
        if has_two_ranges("/proc/self/uid_map") && has_two_ranges("/proc/self/gid_map") {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(
                "the container's uid range was not mapped within 10s: the process that started this one \
                 could not write its map"
                    .to_string(),
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn unshare_user(uid: u32, gid: u32, name: Option<&str>) -> Result<(), String> {
    if unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0 {
        return write_id_maps(uid, gid, name);
    }
    Err(format!(
        "cannot create the container's user namespace ({}). On Ubuntu 24.04 this is AppArmor: \
         kernel.apparmor_restrict_unprivileged_userns=1 refuses user namespaces to unconfined programs, \
         so this helper needs a profile granting `userns,`",
        std::io::Error::last_os_error()
    ))
}

/// Map **root inside to the operator outside**, which is the one mapping an unprivileged process may
/// always write — the `--container-uid-range 0` path, and the reason that path needs no `/etc/subuid`.
///
/// Identity-mapping the operator (what the command sandbox does) would make the container's root uid
/// 1000, and images expect root; mapping inside-0 to the caller gives them root and still makes every
/// file they create on the host the operator's own.
#[cfg(target_os = "linux")]
pub(crate) fn write_id_maps(uid: u32, gid: u32, _name: Option<&str>) -> Result<(), String> {
    use std::io::Write as _;
    // `unshare(CLONE_NEWUSER)` clears the process's dumpability when `suid_dumpable` is 0, which makes
    // its own id-map files root-owned and unwritable; restoring the ordinary state is what lets the
    // writes below happen at all.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
    // A **range** never comes through here: it is written by the process that spawned this one, because
    // `newuidmap` refuses a process that maps itself (`supervise_the_mapped_child`).

    let write = |path: &str, value: &str| -> Result<(), String> {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|mut file| file.write_all(value.as_bytes()))
            .map_err(|err| format!("cannot write {path}: {err}"))
    };
    let deny = write("/proc/self/setgroups", "deny");
    write("/proc/self/uid_map", &format!("0 {uid} 1\n"))?;
    write("/proc/self/gid_map", &format!("0 {gid} 1\n")).map_err(|err| match deny {
        Ok(()) => err,
        Err(refusal) => format!("{err} (and {refusal})"),
    })?;
    Ok(())
}

/// Run one of the setuid id-map helpers, with a sentence when it is not there or refuses.
#[cfg(target_os = "linux")]
/// The range a deployment asks for, checked against what the operator's blocks actually hold.
///
/// **No silent clamp**: a request for 65536 ids answered with 1000 would fail much later, inside a `chown`
/// in some build, with a kernel sentence instead of this one — so a shortfall is refused here, naming what
/// was asked, what the blocks hold, and what to do about it.
#[cfg(target_os = "linux")]
pub(crate) fn available_range(
    requested: u32,
    subuid_count: u32,
    subgid_count: u32,
    name: &str,
) -> Result<u32, String> {
    let available = subuid_count.min(subgid_count);
    if available == 0 {
        return Err(format!(
            "'{name}' has no id range to map: /etc/subuid and /etc/subgid must give it a block (they hold \
             {subuid_count} and {subgid_count} ids). Give it one (`usermod --add-subuids … --add-subgids …`, \
             or the operator's own tool for them), or turn the range off with `--container-uid-range 0`"
        ));
    }
    if requested > available {
        return Err(format!(
            "the container's uid range asks for {requested} ids, and '{name}' has {available}: /etc/subuid \
             holds {subuid_count} and /etc/subgid {subgid_count}. Widen the blocks (`usermod \
             --add-subuids … --add-subgids …`, or the operator's own tool for them), or ask for a range that \
             fits (`--container-uid-range {available}`, or 0 for the one-uid mapping)"
        ));
    }
    Ok(requested)
}

pub(crate) fn map_tool(tool: &str, args: &[&str]) -> Result<(), String> {
    match std::process::Command::new(tool).args(args).output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(format!(
            "{tool} refused the mapping ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "the container uid range needs **{tool}**, which is not installed: it comes from the `uidmap` \
             package (the kernel lets an unprivileged process write exactly one line of its own id map, and \
             a range is a second line). Install it, or turn the range off with `--container-uid-range 0`"
        )),
        Err(err) => Err(format!("cannot run {tool}: {err}")),
    }
}

/// Resolve an OCI `username` against the image's own passwd/group files before entering namespaces.
///
/// The host must never resolve an image user against its own NSS database: `USER local` means the
/// image's `local`, not a host account of that name. Requiring regular database files also prevents an
/// image symlink from turning the lookup into a read of the operator's filesystem.
#[cfg(target_os = "linux")]
pub(crate) fn resolve_user_ids(
    rootfs: &std::path::Path,
    username: Option<&str>,
    fallback_uid: u32,
    fallback_gid: u32,
) -> Result<(u32, u32), String> {
    let Some(username) = username else {
        return Ok((fallback_uid, fallback_gid));
    };
    if username.is_empty() {
        return Ok((fallback_uid, fallback_gid));
    }
    let read_database = |name: &str| -> Result<String, String> {
        let path = rootfs.join("etc").join(name);
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|err| format!("cannot resolve USER '{username}': cannot read image /etc/{name}: {err}"))?;
        if !metadata.file_type().is_file() {
            return Err(format!("cannot resolve USER '{username}': image /etc/{name} is not a regular file"));
        }
        std::fs::read_to_string(&path)
            .map_err(|err| format!("cannot resolve USER '{username}': cannot read image /etc/{name}: {err}"))
    };

    let (user_part, group_part) = username.split_once(':').unwrap_or((username, ""));
    let passwd = read_database("passwd")?;
    let (uid, passwd_gid) = if user_part.is_empty() {
        (fallback_uid, None)
    } else if let Ok(uid) = user_part.parse::<u32>() {
        (uid, None)
    } else {
        let found = passwd.lines().find_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            if name != user_part {
                return None;
            }
            let _password = fields.next()?;
            let uid = fields.next()?.parse::<u32>().ok()?;
            let gid = fields.next()?.parse::<u32>().ok()?;
            Some((uid, gid))
        });
        let (uid, gid) = found.ok_or_else(|| format!("cannot resolve USER '{username}': '{user_part}' is not in the image's /etc/passwd"))?;
        (uid, Some(gid))
    };
    let default_gid = passwd_gid.unwrap_or(fallback_gid);
    let gid = if group_part.is_empty() {
        default_gid
    } else if let Ok(gid) = group_part.parse::<u32>() {
        gid
    } else {
        let groups = read_database("group")?;
        groups
            .lines()
            .find_map(|line| {
                let mut fields = line.split(':');
                let name = fields.next()?;
                if name != group_part {
                    return None;
                }
                let _password = fields.next()?;
                fields.next()?.parse::<u32>().ok()
            })
            .ok_or_else(|| format!("cannot resolve USER '{username}': group '{group_part}' is not in the image's /etc/group"))?
    };
    Ok((uid, gid))
}

/// The operator's own name, for the `/etc/subuid` line that belongs to it.
#[cfg(target_os = "linux")]
pub(crate) fn user_name() -> Option<String> {
    let entry = unsafe { libc::getpwuid(libc::getuid()) };
    if entry.is_null() {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr((*entry).pw_name) };
    name.to_str().ok().map(str::to_string)
}

/// The `<start>:<count>` block `/etc/subuid` (or `/etc/subgid`) gives a user: the line whose first field
/// is the user's **name** or its numeric id.
#[cfg(target_os = "linux")]
pub(crate) fn subid_range(path: &str, name: &str, id: u32) -> Result<(u32, u32), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read {path}, which the uid range needs: {err}"))?;
    Ok(subid_range_in(&text, name, id))
}

/// The block itself, out of the file's text — the parsing, so a test needs no `/etc/subuid`.
#[cfg(target_os = "linux")]
pub(crate) fn subid_range_in(text: &str, name: &str, id: u32) -> (u32, u32) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 3 {
            continue;
        }
        if fields[0] == name || fields[0] == id.to_string() {
            // A line that is not two numbers grants **nothing**: half a block mapped is worse than none,
            // and the caller turns (0, 0) into the sentence naming `/etc/subuid`.
            return match (
                fields[1].trim().parse::<u32>(),
                fields[2].trim().parse::<u32>(),
            ) {
                (Ok(start), Ok(count)) if count > 0 => (start, count),
                _ => (0, 0),
            };
        }
    }
    (0, 0)
}
