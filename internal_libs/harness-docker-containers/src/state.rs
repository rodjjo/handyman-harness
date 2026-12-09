//! One container's record: what it is, what it is doing, and how it ended.
//!
//! The record lives **inside the container's own bundle** (`<bundle>/container.yml`), not in a database,
//! which is the same choice the rest of the harness makes and it has a property worth stating: the
//! bundle *is* the container. Deleting the bundle is deleting the container, so the start-up sweep
//! (which deletes `<db>/runtime/containers` wholesale) cannot leave a record behind that names
//! something gone, and nothing has to be unwound in the right order.
//!
//! Everything here is ephemeral by construction: requirement 4 says a container does not survive the
//! harness, and the only durable things a container touches are the images (in the store) and the named
//! volumes (inside the workspace).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where a container's record is written inside its bundle.
pub const RECORD_FILE: &str = "container.yml";

/// The container's state machine. Every transition is made by the manager, and the two that cannot be
/// undone (`Removed`) are what a stale request is refused against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Made, with a rootfs and a bundle, and no process: `docker create`.
    Created,
    /// A process is running.
    Running,
    /// It ran and stopped; the record keeps its exit status.
    Exited,
    /// It was removed (its bundle is about to be, or already has been).
    Removed,
}

impl Status {
    /// The spelling the Docker API uses for the same states, so a listing can answer a client without a
    /// translation table of its own.
    pub fn as_docker_status(self) -> &'static str {
        match self {
            Status::Created => "created",
            Status::Running => "running",
            Status::Exited => "exited",
            Status::Removed => "removed",
        }
    }

    /// Whether a container in this state has a live process.
    pub fn is_running(self) -> bool {
        matches!(self, Status::Running)
    }
}

/// How a container's process ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exit {
    /// The exit code the process itself reported (128 + signal when a signal killed it, as every shell
    /// and the Docker API agree).
    pub code: i32,
    /// The signal that killed it, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Whether the kernel's OOM killer took it — reported rather than inferred from a 137, because
    /// `docker inspect` distinguishes them and an operator debugging a limit wants to know.
    #[serde(default)]
    pub oom_killed: bool,
}

impl Exit {
    /// A normal exit with a code.
    pub fn code(code: i32) -> Exit {
        Exit { code, signal: None, oom_killed: false }
    }

    /// Killed by a signal.
    pub fn signalled(signal: i32) -> Exit {
        Exit { code: 128 + signal, signal: Some(signal), oom_killed: false }
    }

    /// Whether the container exited successfully.
    pub fn succeeded(&self) -> bool {
        self.code == 0
    }
}

/// A container's health, as `docker ps`'s `(healthy)` and `inspect`'s `State.Health` report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    /// Where the container is: still inside its start period, healthy, or unhealthy.
    pub status: HealthStatus,
    /// How many checks in a row have failed.
    #[serde(default)]
    pub failing_streak: u32,
    /// The last few checks, newest last — Docker keeps five.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<HealthCheck>,
}

/// The three states a healthcheck has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    /// Inside `--start-period`: failures are counted but the container is not called unhealthy yet.
    Starting,
    Healthy,
    Unhealthy,
}

impl HealthStatus {
    /// The word a Docker client prints.
    pub fn as_docker_status(&self) -> &'static str {
        match self {
            HealthStatus::Starting => "starting",
            HealthStatus::Healthy => "healthy",
            HealthStatus::Unhealthy => "unhealthy",
        }
    }
}

/// One run of a container's healthcheck.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
    /// When it started and when it ended (RFC 3339).
    pub start: String,
    pub end: String,
    /// The command's exit code (`-1` when it could not be run at all, as Docker reports it).
    pub exit_code: i32,
    /// What it printed, capped the way Docker caps it.
    pub output: String,
}

impl Health {
    /// The state a container starts a healthcheck in.
    pub fn starting() -> Health {
        Health { status: HealthStatus::Starting, failing_streak: 0, log: Vec::new() }
    }
}

/// How many checks a container's health log keeps, which is Docker's own five.
pub const HEALTH_LOG_LIMIT: usize = 5;

/// A container: its identity, its state and what it was asked to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerRecord {
    /// The id the harness generates and the API accepts (`docker` uses 64 hex characters; a shorter one
    /// is accepted as a prefix, exactly as the Docker CLI does).
    pub id: String,
    /// The container's name, its DNS name on the workspace's network (`ctr-<name>`).
    pub name: String,
    /// The workspace it belongs to: the **scope** of every listing and every control (requirement 10).
    pub workspace: String,
    /// The image it was created from, as a digest (an image cannot move under a running container).
    pub image: String,
    /// The session that created it — a label for the UI, not a boundary (§6.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The command as it is shown by a listing (the effective one, after the image and the caller's
    /// overrides were composed).
    pub command: Vec<String>,
    /// Whether the caller asked for a terminal (the API's `Tty`).
    #[serde(default)]
    pub tty: bool,
    /// Whether the caller kept stdin open (`docker run -i`/`-it`, the API's `OpenStdin`). Kept in the
    /// record because an `attach` is a different call from the create and has to know whether writing to
    /// the container was ever meant to be possible.
    #[serde(default)]
    pub stdin_open: bool,
    /// The named volumes it uses, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    /// The ports published on the workspace's gateway, as the create asked for them (`§13.8`). In the
    /// record, because a stop and a start are different calls and a restart has to publish them again —
    /// and because `docker port`, `ps` and `inspect` read them from here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<crate::network::PortMapping>,
    /// What the container declares it listens on (`EXPOSE`/`--expose`): reported, never published on its
    /// own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
    /// Whether the container is removed when it ends (Docker's `--rm`): kept in the **record** rather than
    /// in memory, because the wait that removes it may be a different call from the create — and because a
    /// record read back from disk has to answer the same question.
    #[serde(default)]
    pub auto_remove: bool,
    /// When it was created (RFC 3339).
    pub created: String,
    /// Its state.
    pub status: Status,
    /// The process's pid while it runs (`None` otherwise). Only meaningful inside this harness process's
    /// lifetime, which is the point: containers die with the harness (requirement 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// PID 1 **inside the container's PID namespace**, as a host-visible pid. The helper's own pid above
    /// is what `exec` joins and `wait` reaps; this one is what `stop` signals, or the helper would be killed
    /// while its child (the container) kept running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_pid: Option<u32>,
    /// The check a **runner** runs periodically while the container is running (`HEALTHCHECK` from the
    /// image, or the client's `--health-cmd`). Kept in the record because the runner is a thread of the
    /// harness and `ps`/`inspect` read the state it writes here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<harness_docker_images::Healthcheck>,
    /// What the last checks said, once a runner has run one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Health>,
    /// When it started, and when it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// How it ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<Exit>,
    /// The signal a plain `stop` sends first (`STOPSIGNAL` from the image, else absent, which means
    /// `SIGTERM`). Kept in the record because stop is a different call from create, and because a
    /// record read back from disk has to answer the same question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    /// The bundle: where its rootfs, overlay, logs and this record live.
    pub bundle: PathBuf,
    /// The address the workspace's network leased it, when it was given one. In the record rather than
    /// in memory, because `start` is a different call from `create` and both need it — and because it
    /// is part of what the container *is* while it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::network::Reservation>,
}

impl ContainerRecord {
    /// A record for a container that has just been created.
    pub fn created(
        id: String,
        name: String,
        workspace: String,
        image: String,
        session: Option<String>,
        command: Vec<String>,
        tty: bool,
        volumes: Vec<String>,
        bundle: PathBuf,
    ) -> ContainerRecord {
        ContainerRecord {
            id,
            name,
            workspace,
            image,
            session,
            command,
            tty,
            stdin_open: false,
            volumes,
            ports: Vec::new(),
            exposed_ports: Vec::new(),
            auto_remove: false,
            created: chrono::Utc::now().to_rfc3339(),
            status: Status::Created,
            pid: None,
            init_pid: None,
            healthcheck: None,
            health: None,
            started_at: None,
            finished_at: None,
            exit: None,
            stop_signal: None,
            bundle,
            network: None,
        }
    }

    /// Where the record is written.
    pub fn path(&self) -> PathBuf {
        self.bundle.join(RECORD_FILE)
    }

    /// Read a record from a bundle.
    pub fn read(bundle: &Path) -> Result<ContainerRecord, String> {
        let path = bundle.join(RECORD_FILE);
        let text = std::fs::read_to_string(&path)
            .map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
        serde_yaml::from_str(&text).map_err(|err| format!("'{}' is not a valid container record: {err}", path.display()))
    }

    /// Write the record, by rename, so a reader never sees half of one.
    pub fn write(&self) -> Result<(), String> {
        let text = serde_yaml::to_string(self).map_err(|err| format!("cannot serialize the container record: {err}"))?;
        let path = self.path();
        let partial = path.with_extension("yml.part");
        // The bundle is made by the manager before the record is written; creating it here too costs
        // nothing and means a record write never depends on somebody else having done it.
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
        }
        std::fs::write(&partial, text).map_err(|err| format!("cannot write '{}': {err}", partial.display()))?;
        std::fs::rename(&partial, &path).map_err(|err| format!("cannot write '{}': {err}", path.display()))
    }

    /// Whether the id a caller gave names this container: `docker` accepts an unambiguous prefix.
    pub fn matches_id(&self, wanted: &str) -> bool {
        self.id == wanted || (wanted.len() >= 6 && self.id.starts_with(wanted))
    }

    /// Move to `Running`, recording the process id and the start time. Refused from a state that cannot run.
    /// `init_pid` defaults to `pid` for a runtime that is a single process (the fake runtime in unit tests).
    pub fn mark_running(&mut self, pid: u32) -> Result<(), String> {
        self.mark_running_with_init(pid, pid)
    }

    /// Move to `Running`, recording both the helper (the process `exec` joins) and the container's own PID 1
    /// (the process `stop` signals).
    pub fn mark_running_with_init(&mut self, pid: u32, init_pid: u32) -> Result<(), String> {
        match self.status {
            Status::Created | Status::Exited => {
                self.status = Status::Running;
                self.pid = Some(pid);
                self.init_pid = Some(init_pid);
                // A restart begins its checks again: the last run's verdict is not this run's. A check the
                // client set to `NONE` is **no** check — it disables the image's — so it gets no health.
                if self.healthcheck.as_ref().map(|check| !check.is_none()).unwrap_or(false) {
                    self.health = Some(Health::starting());
                } else {
                    self.health = None;
                }
                self.started_at = Some(chrono::Utc::now().to_rfc3339());
                // A restart clears the previous end: whatever it did last time is not what it is doing.
                self.finished_at = None;
                self.exit = None;
                Ok(())
            }
            Status::Running => Err(format!("the container {} is already running", self.name)),
            Status::Removed => Err(format!("the container {} has been removed", self.name)),
        }
    }

    /// Move to `Exited`, recording how.
    pub fn mark_exited(&mut self, exit: Exit) -> Result<(), String> {
        if self.status == Status::Removed {
            return Err(format!("the container {} has been removed", self.name));
        }
        self.status = Status::Exited;
        self.pid = None;
        self.init_pid = None;
        self.finished_at = Some(chrono::Utc::now().to_rfc3339());
        self.exit = Some(exit);
        Ok(())
    }

    /// Move to `Removed`.
    pub fn mark_removed(&mut self) {
        self.status = Status::Removed;
        self.pid = None;
        self.init_pid = None;
    }

    /// The state a listing shows, in the words a `docker ps` reader expects.
    pub fn status_line(&self) -> String {
        match (&self.status, &self.exit) {
            (Status::Exited, Some(exit)) if exit.code != 0 => {
                format!("Exited ({})", exit.code)
            }
            (status, _) => {
                let mut line = status.as_docker_status().to_string();
                if let Some(first) = line.get_mut(0..1) {
                    first.make_ascii_uppercase();
                }
                line
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;

    fn a_record(name: &str) -> ContainerRecord {
        ContainerRecord::created(
            format!("{:0>64}", name),
            name.to_string(),
            "workspace-1".to_string(),
            "sha256:abc".to_string(),
            Some("session-1".to_string()),
            vec!["/bin/sh".to_string(), "-c".to_string(), "echo hi".to_string()],
            false,
            vec!["data".to_string()],
            scratch("record").join(name),
        )
    }

    #[test]
    fn a_record_survives_the_round_trip_and_a_document_from_before_a_field_reads() {
        let record = a_record("web");
        std::fs::create_dir_all(&record.bundle).expect("the bundle");
        record.write().expect("the write");
        assert_eq!(ContainerRecord::read(&record.bundle).expect("the read"), record);

        // A record written by a version that had no `tty`/`stdin_open`/`volumes`/`pid` still reads: the
        // fields default rather than failing the read, because a container from an older harness is not
        // corrupt.
        let older = std::fs::read_to_string(record.path()).expect("the record");
        let trimmed: String = older
            .lines()
            .filter(|line| !["tty:", "stdin_open:", "volumes:", "pid:", "session:"].iter().any(|key| line.starts_with(key)))
            .collect::<Vec<_>>()
            .join("\n");
        let back: ContainerRecord = serde_yaml::from_str(&trimmed).expect("an older record");
        assert_eq!(back.name, "web");
        assert!(!back.tty);
        assert!(back.volumes.is_empty());
        assert_eq!(back.pid, None);
        assert_eq!(back.session, None);
        assert_eq!(back.status, Status::Created);
    }

    #[test]
    fn the_state_machine_refuses_a_transition_that_makes_no_sense() {
        let mut record = a_record("web");
        record.mark_running(4242).expect("the first start");
        assert_eq!(record.status, Status::Running);
        assert_eq!(record.pid, Some(4242));
        assert!(record.started_at.is_some());
        // Starting what is already running is refused with a sentence naming it.
        assert_eq!(record.mark_running(1).expect_err("it is already running"), "the container web is already running");

        record.mark_exited(Exit::code(3)).expect("the exit");
        assert_eq!(record.status, Status::Exited);
        assert_eq!(record.pid, None);
        assert_eq!(record.exit.as_ref().map(|exit| exit.code), Some(3));
        assert_eq!(record.status_line(), "Exited (3)");

        // A restart clears the previous end: it is running again, not both.
        record.mark_running(5).expect("the restart");
        assert_eq!(record.exit, None);
        assert_eq!(record.finished_at, None);
        assert_eq!(record.status_line(), "Running");

        // A removed container is the end of the line.
        record.mark_removed();
        assert!(record.mark_running(6).expect_err("it is gone").contains("has been removed"));
        assert!(record.mark_exited(Exit::code(0)).expect_err("it is gone").contains("has been removed"));
    }

    #[test]
    fn a_signal_death_is_the_code_every_shell_would_report() {
        assert_eq!(Exit::signalled(9).code, 137);
        assert_eq!(Exit::signalled(15), Exit { code: 143, signal: Some(15), oom_killed: false });
        assert!(!Exit::signalled(9).succeeded());
        assert!(Exit::code(0).succeeded());
        assert!(!Exit::code(1).succeeded());
    }

    #[test]
    fn an_id_may_be_abbreviated_the_way_the_docker_client_abbreviates_it() {
        let mut record = a_record("web");
        record.id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
        assert!(record.matches_id("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"));
        assert!(record.matches_id("0123456789ab"), "a prefix of six or more");
        assert!(!record.matches_id("01234"), "shorter than six is a name, not an id");
        assert!(!record.matches_id("ffff"), "and a prefix that matches nothing is not this container");
        assert!(!record.matches_id("0123456789abffffff"), "a prefix that diverges does not match");
    }
}

/// One filesystem change a container made, as `docker diff` reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Change {
    /// The path inside the container, absolute.
    pub path: String,
    /// What happened to it.
    pub kind: ChangeKind,
}

/// What happened to a changed path (`docker diff`'s `C`/`A`/`D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ChangeKind {
    /// It exists in the image and its content was replaced.
    Modified,
    /// It did not exist in the image.
    Added,
    /// It existed in the image and was removed.
    Deleted,
}

impl ChangeKind {
    /// The number the Docker API writes for this kind (`docker diff`'s `Kind`).
    pub fn code(&self) -> u8 {
        match self {
            ChangeKind::Modified => 0,
            ChangeKind::Added => 1,
            ChangeKind::Deleted => 2,
        }
    }
}

/// One thing that happened to a container, as `docker events` reads it: the action, which container, and
/// when.
///
/// The bus is **live**: it carries what happens while a client is connected, because a container does not
/// survive the harness (requirement 4) and there is therefore no history to replay — a client that asks
/// what happened before it connected gets the honest answer that nothing is kept.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContainerEvent {
    /// `create`, `start`, `die`, `stop`, `kill` or `destroy` — Docker's own names for the same moments.
    pub action: String,
    /// The container's id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// The workspace it belongs to.
    pub workspace: String,
    /// The exit code, on a `die`/`stop` that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// When it happened (RFC 3339).
    pub time: String,
}
