//! Reading a container: listing, lookup by id or name, `exec`, logs and the archive doors.
//!
//! A child of the manager: it reads the same private fields, so the split needs no accessors.

use super::*;

impl ContainerManager {
    /// Every container of a workspace, in creation order.
    pub fn list(&self, workspace: &WorkspaceRef) -> Result<Vec<ContainerRecord>, String> {
        self.list_by_id(&workspace.id)
    }

    /// One container of a workspace, by id (or an unambiguous prefix of it) or by name.
    ///
    /// A container of **another** workspace is not found, not refused: the scope is the workspace, so
    /// nothing outside it is even named (requirement 10).
    pub fn get(&self, workspace: &WorkspaceRef, id_or_name: &str) -> Result<ContainerRecord, String> {
        self.get_by_id(&workspace.id, id_or_name)
    }

    /// Run one command **inside** a running container and answer what it printed (`docker exec`, the
    /// agent's `container_exec` tool).
    pub fn exec(
        &self,
        workspace: &WorkspaceRef,
        id_or_name: &str,
        command: &[String],
        env: &[String],
    ) -> Result<ExecOutput, String> {
        let record = self.get(workspace, id_or_name)?;
        if !record.status.is_running() {
            return Err(format!(
                "container '{}' is {}, so a command cannot be run inside it: an exec joins a running container's namespaces",
                record.name,
                record.status_line()
            ));
        }
        let pid = record
            .init_pid
            .or(record.pid)
            .ok_or_else(|| format!("container '{}' is running but has no process recorded", record.name))?;
        let spec = load_spec(&record.bundle)?;
        self.runtime.exec(&spec, pid, command, env)
    }

    /// Whether this deployment's runtime can give an `exec` a terminal (`docker exec -t`).
    pub fn supports_tty(&self) -> bool {
        self.runtime.supports_tty()
    }

    /// The same, **with the command's stdio left open**: what an interactive surface needs
    /// (`docker exec -i`/`-it`), where the client's bytes and the command's bytes flow both ways and a
    /// captured answer is not enough. `tty` gives the command a pty inside the container.
    pub fn exec_stream(
        &self,
        workspace: &WorkspaceRef,
        id_or_name: &str,
        command: &[String],
        tty: bool,
        env: &[String],
    ) -> Result<ExecProcess, String> {
        let record = self.get(workspace, id_or_name)?;
        if !record.status.is_running() {
            return Err(format!(
                "container '{}' is {}, so a command cannot be run inside it: an exec joins a running container's namespaces",
                record.name,
                record.status_line()
            ));
        }
        let pid = record
            .init_pid
            .or(record.pid)
            .ok_or_else(|| format!("container '{}' is running but has no process recorded", record.name))?;
        let spec = load_spec(&record.bundle)?;
        self.runtime.exec_stream(&spec, pid, command, tty, env)
    }

    /// A container's log, optionally only its last `tail` lines.
    pub fn logs(&self, workspace: &WorkspaceRef, id_or_name: &str, tail: Option<usize>) -> Result<String, String> {
        let record = self.get(workspace, id_or_name)?;
        let path = record.bundle.join("log");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(format!("cannot read '{}': {err}", path.display())),
        };
        Ok(match tail {
            None => text,
            Some(tail) => {
                let lines: Vec<&str> = text.lines().collect();
                let start = lines.len().saturating_sub(tail);
                let mut kept = lines[start..].join("\n");
                if !kept.is_empty() {
                    kept.push('\n');
                }
                kept
            }
        })
    }

    /// A tar of a path **out of** a container — the Docker archive door (`GET /containers/{id}/archive`).
    ///
    /// The runtime handles both cases: a running container is read in its own mount namespace, and a
    /// stopped one gets a one-shot helper that mounts its overlay; neither path walks a container symlink
    /// from the host's root.
    pub fn archive_out(&self, workspace: &WorkspaceRef, id_or_name: &str, path: &str) -> Result<Vec<u8>, String> {
        let record = self.get(workspace, id_or_name)?;
        let spec = load_spec(&record.bundle)?;
        self.runtime.archive_out(&spec, record.init_pid.or(record.pid), path)
    }

    /// Unpack a tar **into** a container (`PUT /containers/{id}/archive`).
    pub fn archive_in(&self, workspace: &WorkspaceRef, id_or_name: &str, path: &str, archive: &[u8]) -> Result<(), String> {
        let record = self.get(workspace, id_or_name)?;
        let spec = load_spec(&record.bundle)?;
        self.runtime.archive_in(&spec, record.init_pid.or(record.pid), path, archive)
    }

    /// The Docker stat carried by `HEAD /containers/{id}/archive`.
    pub fn archive_stat(&self, workspace: &WorkspaceRef, id_or_name: &str, path: &str) -> Result<crate::archive::PathStat, String> {
        let record = self.get(workspace, id_or_name)?;
        let spec = load_spec(&record.bundle)?;
        self.runtime.archive_stat(&spec, record.init_pid.or(record.pid), path)
    }

    /// Stream a build's upper layer while its mapped user namespace is still alive.
    pub fn archive_upper(
        &self,
        workspace: &WorkspaceRef,
        id_or_name: &str,
        owners: &std::collections::BTreeMap<PathBuf, (u32, u32)>,
        output: &mut dyn std::io::Write,
    ) -> Result<bool, String> {
        let record = self.get(workspace, id_or_name)?;
        let pid = record.init_pid.or(record.pid).ok_or_else(|| format!("build container '{}' is not running", record.name))?;
        let spec = load_spec(&record.bundle)?;
        self.runtime.archive_upper(&spec, pid, owners, output)
    }

    /// Let the host remove a completed build upper without following paths owned by mapped subuids.
    pub fn prepare_upper_for_removal(&self, workspace: &WorkspaceRef, id_or_name: &str) -> Result<(), String> {
        let record = self.get(workspace, id_or_name)?;
        let pid = record.init_pid.or(record.pid).ok_or_else(|| format!("build container '{}' is not running", record.name))?;
        let spec = load_spec(&record.bundle)?;
        self.runtime.prepare_upper_for_removal(&spec, Some(pid))
    }

    /// One workspace's containers, by its id — what the sweeps and the counts use, since neither needs
    /// the workspace's root.
    fn list_by_id(&self, workspace: &str) -> Result<Vec<ContainerRecord>, String> {
        self.list_in(&self.root.join(crate::workspace_key(workspace)))
    }

    /// One **directory's** containers, already keyed on disk.
    ///
    /// Separate from [`Self::list_by_id`] because the sweeps walk the root and already hold directory
    /// names: the name on disk is a workspace *key*, so passing one back through the key function would
    /// look for a directory that never existed.
    pub(crate) fn list_in(&self, dir: &Path) -> Result<Vec<ContainerRecord>, String> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("cannot read '{}': {err}", dir.display())),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            match ContainerRecord::read(&entry.path()) {
                Ok(record) => records.push(record),
                // A bundle without a readable record is a container somebody deleted files from; it is
                // skipped with a line, exactly as the image catalogue skips a broken document.
                Err(err) => harness_log::warn(
                    "harness-docker-containers",
                    format!("skipping '{}': {err}", entry.path().display()),
                ),
            }
        }
        records.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
        Ok(records)
    }

    /// One container by workspace id.
    fn get_by_id(&self, workspace: &str, id_or_name: &str) -> Result<ContainerRecord, String> {
        if let Some(record) = self.find_by_name(workspace, id_or_name)? {
            return Ok(record);
        }
        let matches: Vec<ContainerRecord> = self
            .list_by_id(workspace)?
            .into_iter()
            .filter(|record| record.matches_id(id_or_name))
            .collect();
        match matches.len() {
            0 => Err(format!("no container '{id_or_name}' is in this workspace")),
            1 => Ok(matches.into_iter().next().expect("one")),
            // Two containers cannot share an id, but two *prefixes* can: the refusal is the Docker
            // client's own, and it says what to do about it.
            _ => Err(format!("'{id_or_name}' matches more than one container; use more of the id")),
        }
    }

    /// A container of this workspace by name, or `None`.
    pub(crate) fn find_by_name(&self, workspace: &str, name: &str) -> Result<Option<ContainerRecord>, String> {
        Ok(self.list_by_id(workspace)?.into_iter().find(|record| record.name == name))
    }
}
