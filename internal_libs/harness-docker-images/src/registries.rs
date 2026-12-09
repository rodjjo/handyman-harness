//! **Registries and their credentials** (`specs/feature-sandboxed-containers.md` §8.1, §8.3).
//!
//! A pull needs a username and a token for a private registry, and neither may be written down: the
//! harness's habit for a secret is a `${VAR}` **reference** to a variable of the harness **process**
//! (the providers' `api_key` and the MCP servers' environments do the same), so the file an operator
//! (or this API) writes carries `password: ${GHCR_TOKEN}` and the value is expanded when a pull runs.
//!
//! The list is one YAML document at `<db>/container-images/registries.yml`, beside the catalogue it
//! belongs to, and it is read **per pull** rather than cached: an entry edited from the settings modal
//! takes effect on the next pull, which is what an operator who just fixed a token expects. A missing
//! file is an empty list — a deployment with nothing private needs no file at all — and a document that
//! cannot be read is a sentence rather than a silent "no credentials".
//!
//! Matching is by **host**: the registry a reference's requests actually go to (`registry-1.docker.io`
//! for `docker.io`), so one entry covers every repository on that registry and an entry's `name` is the
//! label the operator gave it.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::registry::RegistryCredentials;

/// One registry an operator declared, with the credentials to use for it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Registry {
    /// The registry's host (`ghcr.io`), which is what a pull matches on — or, for a registry that is not
    /// reached by host name (a mirror), a label; `url` then says where it is.
    pub name: String,
    /// The registry's URL (`https://ghcr.io`), when the operator wrote one. Its host wins over `name`
    /// for matching when both are given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The user name, when the registry wants one. A `${VAR}` reference is expanded like the password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// The password or token — normally a `${VAR}` reference, so the secret itself is nowhere in the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl Registry {
    /// The host this entry is for: the host of `url` when there is one, else `name`.
    pub fn host(&self) -> &str {
        match self.url.as_deref().and_then(host_of) {
            Some(host) => host,
            None => self.name.as_str(),
        }
    }

    /// The credentials to send, with every `${VAR}` expanded from the harness process's environment.
    ///
    /// `None` when the entry names neither a user nor a password: an entry with a username and no
    /// password is still credentials (some registries take a token as the user name), and an entry with
    /// a password and no user name sends the password as the user name — which is what a token-only
    /// registry expects.
    pub fn credentials(&self, lookup: impl Fn(&str) -> Option<String>) -> Option<RegistryCredentials> {
        let expand = |value: &str| harness_database::interpolate(value, &lookup);
        match (&self.username, &self.password) {
            (None, None) => None,
            (user, password) => Some(RegistryCredentials {
                username: user.as_deref().map(expand).unwrap_or_default(),
                password: password.as_deref().map(expand).unwrap_or_default(),
            }),
        }
    }
}

/// The registries an operator declared, in one document.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RegistryList {
    #[serde(default)]
    pub registries: Vec<Registry>,
}

impl RegistryList {
    /// The list in `path`, or an empty list when there is no file — a deployment that pulls only public
    /// images needs none.
    pub fn load(path: &Path) -> Result<RegistryList, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(RegistryList::default()),
            Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
        };
        if text.trim().is_empty() {
            return Ok(RegistryList::default());
        }
        serde_yaml::from_str(&text).map_err(|err| format!("{} is not a registry list: {err}", path.display()))
    }

    /// Write the list, by **rename**: a crash mid-write leaves the previous document, never half of one.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
        let text = serde_yaml::to_string(self).map_err(|err| format!("cannot write the registry list: {err}"))?;
        let scratch = path.with_extension("yml.tmp");
        std::fs::write(&scratch, text).map_err(|err| format!("cannot write {}: {err}", scratch.display()))?;
        std::fs::rename(&scratch, path).map_err(|err| format!("cannot replace {}: {err}", path.display()))
    }

    /// The entry for a host, when one is declared. A host with a port matches an entry that names it,
    /// and `docker.io`/`index.docker.io` are the same registry.
    pub fn for_host(&self, host: &str) -> Option<&Registry> {
        let wanted = normalize_host(host);
        self.registries.iter().find(|entry| normalize_host(entry.host()) == wanted)
    }

    /// Add an entry, replacing one with the same name (the operator editing rather than duplicating).
    pub fn upsert(&mut self, registry: Registry) -> Result<(), String> {
        if registry.name.trim().is_empty() {
            return Err("a registry needs a name (the host it is for, or a label of your own)".to_string());
        }
        match self.registries.iter().position(|entry| entry.name == registry.name) {
            Some(index) => self.registries[index] = registry,
            None => self.registries.push(registry),
        }
        self.registries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(())
    }

    /// Remove an entry by name, answering whether it was there.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.registries.len();
        self.registries.retain(|entry| entry.name != name);
        before != self.registries.len()
    }
}

/// The host of a URL, without its scheme, path or credentials — `https://ghcr.io/v2/` is `ghcr.io`.
fn host_of(url: &str) -> Option<&str> {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let host = after_scheme.split('/').next()?;
    let host = host.rsplit('@').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// The one spelling of a host that matching uses: lower-case, and Docker Hub's two legacy names folded
/// into the one an operator writes.
fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('/').to_ascii_lowercase();
    match host.as_str() {
        "index.docker.io" | "registry-1.docker.io" | "registry.docker.io" => "docker.io".to_string(),
        _ => host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        harness_docker_testkit::tidy("harness-docker-registries-");
        let dir = std::env::temp_dir().join(format!(
            "harness-docker-registries-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    #[test]
    fn a_registry_list_round_trips_and_matches_by_host() {
        let dir = scratch("round-trip");
        let path = dir.join("registries.yml");
        // A deployment with no file has no credentials, and that is not an error.
        assert_eq!(RegistryList::load(&path).expect("no file"), RegistryList::default());
        assert_eq!(RegistryList::load(&path).expect("no file").for_host("ghcr.io"), None);

        let mut list = RegistryList::default();
        list.upsert(Registry {
            name: "ghcr.io".to_string(),
            url: Some("https://ghcr.io".to_string()),
            username: Some("operator".to_string()),
            password: Some("${GHCR_TOKEN}".to_string()),
        })
        .expect("the entry");
        list.upsert(Registry {
            name: "internal".to_string(),
            url: Some("https://registry.internal:5000".to_string()),
            username: None,
            password: None,
        })
        .expect("a registry with no credentials is still a registry");
        list.save(&path).expect("the save");

        let back = RegistryList::load(&path).expect("the load");
        assert_eq!(back, list, "what was written is what is read");
        assert_eq!(back.for_host("ghcr.io").map(|entry| entry.name.clone()), Some("ghcr.io".to_string()));
        assert_eq!(
            back.for_host("registry.internal:5000").map(|entry| entry.name.clone()),
            Some("internal".to_string()),
            "the URL's host is what matching uses"
        );
        assert_eq!(back.for_host("quay.io"), None);

        // Re-adding a name replaces the entry rather than duplicating it (the operator editing), and
        // removing one answers whether it was there.
        let mut edited = back.clone();
        edited
            .upsert(Registry { name: "ghcr.io".to_string(), url: None, username: Some("someone".to_string()), password: None })
            .expect("the edit");
        assert_eq!(edited.registries.len(), 2, "replaced, not appended: {:?}", edited.registries);
        assert!(edited.remove("ghcr.io"));
        assert!(!edited.remove("ghcr.io"), "removing what is not there is not an error, it is a false");
        assert!(edited.upsert(Registry::default()).is_err(), "a registry needs a name");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_var_reference_is_expanded_from_the_harness_process_not_written_down() {
        let dir = scratch("credentials");
        let path = dir.join("registries.yml");
        let list = RegistryList {
            registries: vec![Registry {
                name: "ghcr.io".to_string(),
                url: None,
                username: Some("${GHCR_USER}".to_string()),
                password: Some("${GHCR_TOKEN}".to_string()),
            }],
        };
        list.save(&path).expect("the save");
        // The file holds the **reference**, which is the point: the secret is nowhere on disk.
        let text = std::fs::read_to_string(&path).expect("the file");
        assert!(text.contains("${GHCR_TOKEN}"), "{text}");
        assert!(!text.contains("s3cret"), "{text}");

        let entry = list.for_host("ghcr.io").expect("the entry");
        let credentials = entry
            .credentials(|name| match name {
                "GHCR_USER" => Some("operator".to_string()),
                "GHCR_TOKEN" => Some("s3cret".to_string()),
                _ => None,
            })
            .expect("credentials");
        assert_eq!(credentials.username, "operator");
        assert_eq!(credentials.password, "s3cret");

        // A variable the harness does not have expands to nothing rather than failing the pull, and an
        // entry with no user and no password asks for nothing at all.
        let credentials = entry.credentials(|_| None).expect("still credentials");
        assert_eq!(credentials.username, "");
        assert_eq!(credentials.password, "");
        assert!(Registry { name: "quay.io".to_string(), ..Registry::default() }.credentials(|_| None).is_none());

        // Docker Hub's names are one registry, whichever spelling a reference used.
        let hub = RegistryList {
            registries: vec![Registry { name: "docker.io".to_string(), ..Registry::default() }],
        };
        assert!(hub.for_host("registry-1.docker.io").is_some(), "the API host is Docker Hub");
        assert!(hub.for_host("index.docker.io").is_some(), "and so is the legacy name");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
