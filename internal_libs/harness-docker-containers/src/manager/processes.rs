//! The process table and stat collection: `docker top` and `docker stats`, read from the kernel's
//! own `/proc` and cgroup v2 files.
//!
//! A child of the manager: it reads the same private fields, so the split needs no accessors.

use super::*;

impl ContainerManager {
    /// What a running container is using, as `docker stats` reads it: memory, CPU time and process count,
    /// straight out of the container's own **cgroup v2** (`/sys/fs/cgroup/<the container's path>`).
    ///
    /// Two numbers are the host's rather than the container's, and deliberately so: `system_cpu_usage` is
    /// the machine's own CPU time (what a client divides by to compute a percentage, exactly as Docker's
    /// API reports it) and `online_cpus` is how many it has. `memory.limit` may be the literal `max` when
    /// nothing set one, and that is reported as the host's total, because "no limit" and "the whole
    /// machine" are the same number to a reader.
    pub fn stats(&self, workspace: &WorkspaceRef, id_or_name: &str) -> Result<ContainerStats, String> {
        let record = self.get(workspace, id_or_name)?;
        let Some(pid) = record.pid.filter(|_| record.status.is_running()) else {
            return Err(format!(
                "container '{}' is {}, so it has nothing to measure",
                record.name,
                record.status_line()
            ));
        };
        let cgroup = cgroup_of(pid)?;
        let usage = read_number(&cgroup.join("memory.current")).unwrap_or(0);
        let limit = read_number(&cgroup.join("memory.max")).unwrap_or_else(|| memory_total());
        let (cpu_usec, user_usec, system_usec) = cpu_stat(&cgroup.join("cpu.stat"));
        let pids = read_number(&cgroup.join("pids.current")).unwrap_or(0);
        Ok(ContainerStats {
            id: record.id.clone(),
            name: record.name.clone(),
            read: chrono::Utc::now().to_rfc3339(),
            memory_usage: usage,
            memory_limit: limit,
            cpu_total_ns: cpu_usec.saturating_mul(1_000),
            cpu_user_ns: user_usec.saturating_mul(1_000),
            cpu_system_ns: system_usec.saturating_mul(1_000),
            system_cpu_ns: system_cpu_ns(),
            online_cpus: online_cpus(),
            pids,
        })
    }

    /// The processes running **inside** a container, as `docker top` reads them.
    ///
    /// The container's processes are its own init process and its descendants, walked through each of
    /// their `/proc/<pid>/task/<tid>/children`, and every row says the pid the process has **inside the
    /// container** (`NSpid`'s last field) rather than the host pid nobody in there can see. The user is
    /// the container's own (0: one uid is mapped, §7.2), the start time comes from the process's own
    /// `starttime` against the host's boot time, and `TIME` is the CPU time it has used. The columns this
    /// process cannot measure honestly — the CPU-utilisation percentage and the controlling terminal —
    /// are a `-` rather than a zero: a number that was invented would be worse than a blank.
    pub fn processes(&self, workspace: &WorkspaceRef, id_or_name: &str) -> Result<Vec<ProcessRow>, String> {
        let record = self.get(workspace, id_or_name)?;
        let Some(pid) = record.pid.filter(|_| record.status.is_running()) else {
            return Err(format!(
                "container '{}' is {}, so it has no processes to list",
                record.name,
                record.status_line()
            ));
        };
        let host_pids = descendants(pid);
        let boot = boot_time();
        let ticks = ticks_per_second();
        let in_namespace: std::collections::BTreeMap<u32, u32> =
            host_pids.iter().filter_map(|pid| namespace_pid(*pid).map(|ns| (*pid, ns))).collect();
        let mut rows = Vec::new();
        for host in &host_pids {
            let Some(ns_pid) = in_namespace.get(host).copied() else { continue };
            let stat = read_stat(*host).ok_or_else(|| format!("cannot read /proc/{host}/stat"))?;
            let parent = in_namespace.get(&stat.ppid).copied().unwrap_or(0);
            let uid = read_uid(*host).unwrap_or(0);
            // The container's own uid: the operator's uid *is* 0 inside it (the one mapping).
            let uid = if uid == unsafe { libc::getuid() } { 0 } else { uid };
            let started = boot + (stat.starttime / ticks);
            let cpu = (stat.utime + stat.stime) / ticks;
            rows.push(ProcessRow {
                user: uid.to_string(),
                pid: ns_pid.to_string(),
                parent: parent.to_string(),
                cpu: "-".to_string(),
                started: clock(started),
                terminal: "-".to_string(),
                time: clock(cpu),
                command: command_line(*host),
            });
        }
        Ok(rows)
    }
}

/// What one `docker stats` sample says about a container.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContainerStats {
    /// The container's id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// When the sample was taken (RFC 3339).
    pub read: String,
    /// Memory in use, in bytes (`memory.current`).
    pub memory_usage: u64,
    /// The ceiling, in bytes (`memory.max`; the host's total when nothing set one).
    pub memory_limit: u64,
    /// Total CPU time used, in nanoseconds.
    pub cpu_total_ns: u64,
    /// The user part of it.
    pub cpu_user_ns: u64,
    /// The system part of it.
    pub cpu_system_ns: u64,
    /// The **host's** CPU time, which is what a client's percentage is computed against.
    pub system_cpu_ns: u64,
    /// How many CPUs the host has.
    pub online_cpus: u64,
    /// Processes (threads) in the container's cgroup.
    pub pids: u64,
}

/// The cgroup v2 directory a process is in: `/proc/<pid>/cgroup`'s `0::<path>` line joined to the
/// hierarchy's mount point.
pub(crate) fn cgroup_of(pid: u32) -> Result<PathBuf, String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .map_err(|err| format!("cannot read the container's cgroup: {err}"))?;
    let path = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::trim)
        .ok_or_else(|| "the container is not in a cgroup v2 hierarchy, so there is nothing to measure".to_string())?;
    let root = PathBuf::from("/sys/fs/cgroup");
    let directory = root.join(path.trim_start_matches('/'));
    if !directory.is_dir() {
        return Err(format!("the container's cgroup {} is not readable", directory.display()));
    }
    Ok(directory)
}

/// One number out of a cgroup file (`max` and an unreadable file both answer `None`).
pub(crate) fn read_number(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// `cpu.stat`'s `usage_usec`, `user_usec` and `system_usec`, in microseconds.
pub(crate) fn cpu_stat(path: &Path) -> (u64, u64, u64) {
    let Ok(text) = std::fs::read_to_string(path) else { return (0, 0, 0) };
    let mut usage = 0;
    let mut user = 0;
    let mut system = 0;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else { continue };
        let value: u64 = value.parse().unwrap_or(0);
        match key {
            "usage_usec" => usage = value,
            "user_usec" => user = value,
            "system_usec" => system = value,
            _ => {}
        }
    }
    (usage, user, system)
}

/// The host's own CPU time in nanoseconds (`/proc/stat`'s first `cpu` line, in USER_HZ).
pub(crate) fn system_cpu_ns() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/stat") else { return 0 };
    let Some(line) = text.lines().find(|line| line.starts_with("cpu ")) else { return 0 };
    let total: u64 = line
        .split_whitespace()
        .skip(1)
        .filter_map(|value| value.parse::<u64>().ok())
        .sum();
    // 100 ticks a second on every Linux this runs on; a second is 1e9 ns, so a tick is 1e7.
    total.saturating_mul(10_000_000)
}

/// How many CPUs the host has.
pub(crate) fn online_cpus() -> u64 {
    std::fs::read_to_string("/proc/cpuinfo")
        .map(|text| text.lines().filter(|line| line.starts_with("processor")).count() as u64)
        .unwrap_or(1)
        .max(1)
}

/// The host's memory in bytes (`/proc/meminfo`).
pub(crate) fn memory_total() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("MemTotal:"))
                .and_then(|value| value.split_whitespace().next())
                .and_then(|kilobytes| kilobytes.parse::<u64>().ok())
        })
        .map(|kilobytes| kilobytes * 1024)
        .unwrap_or(0)
}

/// One row of a container's process table (`docker top`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRow {
    /// The user the process runs as, **inside** the container (0 for the one mapped uid).
    pub user: String,
    /// The pid inside the container, which is the number the process itself would report.
    pub pid: String,
    /// Its parent, likewise inside the container.
    pub parent: String,
    /// CPU utilisation: `-`, because a percentage needs a sampling interval this call does not have.
    pub cpu: String,
    /// When it started, as `h:mm:ss` since boot.
    pub started: String,
    /// Its controlling terminal: `-`, because the harness gives a container no terminal yet.
    pub terminal: String,
    /// The CPU time it has used.
    pub time: String,
    /// Its command line.
    pub command: String,
}

impl ProcessRow {
    /// The column titles, in the order `docker top` prints them.
    pub fn titles() -> Vec<&'static str> {
        vec!["UID", "PID", "PPID", "C", "STIME", "TTY", "TIME", "CMD"]
    }

    /// The row's cells, in the same order.
    pub fn cells(&self) -> Vec<String> {
        vec![
            self.user.clone(),
            self.pid.clone(),
            self.parent.clone(),
            self.cpu.clone(),
            self.started.clone(),
            self.terminal.clone(),
            self.time.clone(),
            self.command.clone(),
        ]
    }
}

/// A process's own numbers out of `/proc/<pid>/stat`.
pub(crate) struct Stat {
    pub(crate) ppid: u32,
    utime: u64,
    stime: u64,
    pub(crate) starttime: u64,
}

/// The live processes in a pid namespace: the process itself and every descendant, breadth first.
pub(crate) fn descendants(pid: u32) -> Vec<u32> {
    let mut found = vec![pid];
    let mut index = 0;
    while index < found.len() {
        let current = found[index];
        index += 1;
        for child in children_of(current) {
            if !found.contains(&child) {
                found.push(child);
            }
        }
    }
    found
}

/// Every thread's `children` of one process, which is how a process tree is walked from `/proc`.
pub(crate) fn children_of(pid: u32) -> Vec<u32> {
    let mut children = Vec::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return children };
    for task in tasks.flatten() {
        let Ok(text) = std::fs::read_to_string(task.path().join("children")) else { continue };
        for value in text.split_whitespace() {
            if let Ok(child) = value.parse::<u32>() {
                children.push(child);
            }
        }
    }
    children
}

/// The pid a process has **inside** its own namespace (`NSpid`'s last field).
pub(crate) fn namespace_pid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with("NSpid:"))?;
    line.split_whitespace().skip(1).last()?.parse().ok()
}

pub(crate) fn read_uid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// `/proc/<pid>/stat`, parsed after the last `)` — the command's own name may contain spaces and
/// parentheses, and a naive split reads the wrong fields.
pub(crate) fn read_stat(pid: u32) -> Option<Stat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &text[text.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the command: state(0), ppid(1), … utime(11), stime(12), … starttime(19).
    Some(Stat {
        ppid: fields.get(1)?.parse().ok()?,
        utime: fields.get(11)?.parse().ok()?,
        stime: fields.get(12)?.parse().ok()?,
        starttime: fields.get(19)?.parse().ok()?,
    })
}

/// The command line, with the NUL separators `/proc` uses turned into spaces.
pub(crate) fn command_line(pid: u32) -> String {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return String::new() };
    let parts: Vec<&[u8]> = bytes.split(|byte| *byte == 0).filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        // A kernel thread, or a process that rewrote its own argv: the name in brackets is all there is.
        return std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|name| format!("[{}]", name.trim())).unwrap_or_default();
    }
    parts
        .iter()
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The host's boot time, from `/proc/stat`, so a process's own `starttime` becomes a clock time.
pub(crate) fn boot_time() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/stat") else { return 0 };
    text.lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

pub(crate) fn ticks_per_second() -> u64 {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 {
        ticks as u64
    } else {
        100
    }
}

/// Seconds as `h:mm:ss`, the way a process table prints a duration.
pub(crate) fn clock(seconds: u64) -> String {
    format!("{}:{:02}:{:02}", seconds / 3600, (seconds % 3600) / 60, seconds % 60)
}
