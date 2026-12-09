//! The workspace's named volumes (`docker volume ls`/`inspect`), plus the container census and the
//! image digests a container pins that a prune must keep.
//!
//! A child of the manager: it reads the same private fields, so the split needs no accessors.

use super::*;

impl ContainerManager {
    /// The workspace's named volumes, in name order — what `docker volume ls` lists.
    ///
    /// A volume is a **directory of the workspace** (`<ws>/.harness/containers/volumes/<name>`, §7.5), so
    /// listing one is listing a directory and nothing is stored twice.
    pub fn volumes(&self, workspace: &WorkspaceRef) -> Result<Vec<Volume>, String> {
        let root = crate::spec::volume_root(&workspace.root);
        let Ok(entries) = std::fs::read_dir(&root) else { return Ok(Vec::new()) };
        let mut volumes: Vec<Volume> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .map(|name| Volume {
                mountpoint: root.join(&name).to_string_lossy().into_owned(),
                name,
            })
            .collect();
        volumes.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(volumes)
    }

    /// One volume, as `docker volume inspect` reads it.
    pub fn volume(&self, workspace: &WorkspaceRef, name: &str) -> Result<Volume, String> {
        validate_volume_name(name)?;
        let mountpoint = crate::spec::volume_root(&workspace.root).join(name);
        if !mountpoint.is_dir() {
            return Err(format!("no volume '{name}' is in this workspace"));
        }
        Ok(Volume { name: name.to_string(), mountpoint: mountpoint.to_string_lossy().into_owned() })
    }

    /// Create an empty named volume (`docker volume create`).
    pub fn create_named_volume(&self, workspace: &WorkspaceRef, name: &str) -> Result<Volume, String> {
        validate_volume_name(name)?;
        let mountpoint = crate::spec::volume_root(&workspace.root).join(name);
        std::fs::create_dir_all(&mountpoint)
            .map_err(|err| format!("cannot create the volume '{}': {err}", mountpoint.display()))?;
        Ok(Volume { name: name.to_string(), mountpoint: mountpoint.to_string_lossy().into_owned() })
    }

    /// Remove a named volume, refusing while any container of the workspace still mounts it — unless the
    /// caller asked to **force** it, which is what `docker volume rm -f` means.
    ///
    /// The check is the containers' own OCI documents: a mount whose source is inside the volume's
    /// directory is a container using it, and removing the directory under a running container would take
    /// files the container is still writing to. `docker volume rm` answers the same way (a 409), and the
    /// sentence names the container rather than the rule.
    pub fn remove_named_volume(&self, workspace: &WorkspaceRef, name: &str, force: bool) -> Result<(), String> {
        validate_volume_name(name)?;
        let root = crate::spec::volume_root(&workspace.root);
        let mountpoint = root.join(name);
        if !mountpoint.is_dir() {
            return Err(format!("no volume '{name}' is in this workspace"));
        }
        for record in self.list(workspace)?.into_iter().filter(|_| !force) {
            let spec = record.bundle.join("config.json");
            let Ok(text) = std::fs::read_to_string(&spec) else { continue };
            if text.contains(&mountpoint.to_string_lossy().to_string()) {
                return Err(format!(
                    "the volume '{name}' is in use by container '{}' ({}): remove the container first, or keep the volume",
                    record.name, record.id
                ));
            }
        }
        remove_volume(&root, name)
    }

    /// How many containers there are, how many are running, and across how many workspaces — what
    /// `docker info` reports and a sweep counts.
    pub fn census(&self) -> Result<(usize, usize, usize), String> {
        let mut total = 0;
        let mut running = 0;
        let mut workspaces = 0;
        for workspace in self.workspaces()? {
            let records = self.list_in(&self.root.join(&workspace))?;
            total += records.len();
            running += records.iter().filter(|record| record.status.is_running()).count();
            workspaces += 1;
        }
        Ok((total, running, workspaces))
    }

    /// Every image digest a container of **any** workspace was created from.
    ///
    /// What a prune must never remove: a container's rootfs is already unpacked, but its record names the
    /// image, and a restart, a `commit`, a `save` or a second container of it needs the blobs back. The
    /// walk is the runtime directory itself, so it costs nothing to keep and cannot drift out of step with
    /// what is really there.
    pub fn referenced_images(&self) -> Result<std::collections::BTreeSet<String>, String> {
        let mut digests = std::collections::BTreeSet::new();
        for workspace in self.workspaces()? {
            for record in self.list_in(&self.root.join(&workspace))? {
                digests.insert(record.image.clone());
            }
        }
        Ok(digests)
    }
}

/// One of a workspace's named volumes (`docker volume ls`/`inspect`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Volume {
    /// The name the caller uses.
    pub name: String,
    /// Where it lives: `<ws>/.harness/containers/volumes/<name>` (§7.5).
    pub mountpoint: String,
}

/// A volume's name is a DNS-ish label: it becomes a directory name, so a name that could climb out of the
/// volumes directory is refused before anything touches the filesystem.
pub(crate) fn validate_volume_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 128 {
        return Err("a volume needs a name of 1 to 128 characters".to_string());
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!("'{name}' is not a valid volume name (letters, digits, '-', '_', '.')"));
    }
    if name.starts_with('.') || name.contains("..") {
        return Err(format!("'{name}' is not a valid volume name (it must not start with '.' or contain '..')"));
    }
    Ok(())
}
