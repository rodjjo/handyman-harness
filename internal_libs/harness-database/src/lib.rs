//! # harness-database
//!
//! Persistence for the harness's **workspaces** and their **session history**.
//! Everything lives inside a single directory (configured with `--database-dir`,
//! `temp/harness-db` during development). The on-disk layout is:
//!
//! ```text
//! database-dir/workspace_<uuid>.yaml                 # one file per workspace
//! database-dir/<wp_uuid>/session_<uuid>.yaml          # one file per session, under its workspace
//! ```
//!
//! A [`Workspace`] records the workspace's own metadata (its display name,
//! visibility, creation date and the on-disk root directory it points at). A
//! [`Session`] records one conversation: which workspace it belongs to, its id,
//! name, the last-used model, its creation date and the list of chat messages it
//! contains.
//!
//! The store is a plain [`Database`] handle rooted at `database-dir`. It is
//! synchronous (small, local YAML files) and therefore cheap to call from an
//! async worker without blocking meaningfully. [`harness_core`] is the only
//! component that talks to it; it persists a session **after each completed
//! message** (never while a stream is mid-flight) so parallel sessions are all
//! durable without performance regressions.
//!
//! ```mermaid
//! flowchart LR
//!   Core["harness-core"] -->|create/rename/delete| DB["Database"]
//!   DB --> W["workspace_<uuid>.yaml"]
//!   DB --> S["<wp_uuid>/session_<uuid>.yaml"]
//!   Core -->|persist each completed message| S
//! ```

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use harness_client::api::Message;
use harness_surface::{Event, EventLog};

/// Rebuild a [`EventLog`] from a session's persisted event log.
///
/// The log's own sequence numbers are the addressing scheme the shadowing
/// operations (`CompactionSummary` ranges, `CompactionPrune` targets) depend on,
/// so this reproduces the identical Surface. It is the inverse of
/// [`EventLog::events`], so a round-trip through disk preserves the conversation
/// replay-deterministically ([Invariant #1]). Legacy sessions stored with the
/// pre-event-sourcing `messages`-only format have an empty `events` and migrate
/// lazily when first loaded.
pub fn log_from_events(events: &[Event]) -> EventLog {
    EventLog::from_events(events)
}

/// The default database directory used during development (`temp/harness-db`).
pub const DEFAULT_DATABASE_DIR: &str = "temp/harness-db";

/// A workspace whose conversations are listed in the side panel.
pub const VISIBILITY_LISTING: &str = "listing";

/// A workspace whose conversations are hidden from the side panel.
pub const VISIBILITY_ARCHIVED: &str = "archived";

fn default_visibility() -> String {
    VISIBILITY_LISTING.to_string()
}

/// Today's date as `YYYY-MM-DD` — the value used for new `created` fields
/// (workspaces and sessions). Public so the in-memory session layer can seed a
/// freshly created `Session` without re-implementing the date format.
pub fn today() -> String {
    // Stored as `YYYY-MM-DD` so it sorts lexicographically = chronologically,
    // which is exactly what the side panel needs to show newest first.
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// An error raised while reading, writing or parsing the database.
#[derive(Debug)]
pub enum DatabaseError {
    /// A filesystem operation failed.
    Io(std::io::Error),
    /// A YAML file could not be (de)serialized.
    Yaml(serde_yaml::Error),
    /// The requested workspace does not exist.
    WorkspaceNotFound(String),
    /// The requested session does not exist.
    SessionNotFound(String),
    /// A path supplied by the caller is not a directory.
    NotADirectory(PathBuf),
    /// A caller-supplied value cannot be used, with the operator's sentence.
    Invalid(String),
}

impl std::fmt::Display for DatabaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DatabaseError::Io(e) => write!(f, "database io error: {e}"),
            DatabaseError::Yaml(e) => write!(f, "database yaml error: {e}"),
            DatabaseError::WorkspaceNotFound(id) => write!(f, "workspace not found: {id}"),
            DatabaseError::SessionNotFound(id) => write!(f, "session not found: {id}"),
            DatabaseError::NotADirectory(p) => write!(f, "not a directory: {p:?}"),
            DatabaseError::Invalid(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for DatabaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DatabaseError::Io(e) => Some(e),
            DatabaseError::Yaml(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for DatabaseError {
    fn from(value: std::io::Error) -> Self {
        DatabaseError::Io(value)
    }
}

impl From<serde_yaml::Error> for DatabaseError {
    fn from(value: serde_yaml::Error) -> Self {
        DatabaseError::Yaml(value)
    }
}

/// A workspace: a folder of related conversations plus the on-disk root the
/// tools resolve their paths against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    /// The workspace uuid (`workspace_<uuid>.yaml`).
    pub id: String,
    /// The display name shown in the side panel.
    pub name: String,
    /// `listing` (visible) or `archived` (hidden). Defaults to `listing`.
    #[serde(rename = "visibility", default = "default_visibility")]
    pub visibility: String,
    /// Creation date (`YYYY-MM-DD`), used for sorting newest-first.
    pub created: String,
    /// The full, normalized path to the root directory of the workspace.
    pub path: String,
    /// Whether this workspace's sessions may have a screen at all.
    ///
    /// A workspace without a desktop is an ordinary workspace: commands, files, jobs and the network
    /// are exactly the same, but no session of it starts the in-process X server and no session's
    /// model is offered the screen tools. Most workspaces do not need one, so a **new** workspace is
    /// created with this off.
    ///
    /// A file written before this field existed has no `desktop` key, and the default is therefore
    /// `true`: an upgrade must not take away a desktop that was already there.
    #[serde(default = "desktop_enabled_when_absent")]
    pub desktop: bool,
    /// The size the desktop is created at for this workspace's sessions (`"1920x1080"`), or `None`
    /// for the deployment's default (`HARNESS_DESKTOP_GEOMETRY`, `1280x800` out of the box).
    ///
    /// A workspace attribute rather than a deployment one because a screen's size follows what the
    /// sessions in it do: a workspace of browser work wants the bigger screen, one that drives a
    /// single small tool does not, and changing it should not resize everybody else's desktop. A file
    /// written before the field existed has none, which *is* the default — nothing is lost on
    /// upgrade, and the screen is the size it always was.
    ///
    /// Stored as the operator wrote it, normalized by the API (`WxH`). `None` and an unreadable
    /// value both mean "the default size", because a screen must always be startable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_geometry: Option<String>,
    /// Whether this workspace's sessions may use the host's GPU devices.
    ///
    /// Absent — a new workspace, or a file written before the field existed — means **off**. Unlike
    /// `desktop`, which reads as *on* when absent so an upgrade cannot take a screen away, nothing is
    /// lost here: the sandbox has never had a GPU node, so reading an old file as off is exactly what
    /// it had. A workspace that needs the device is one an operator switched on
    /// (`specs/works-gpu-access-specs.md`).
    #[serde(default)]
    pub gpu: bool,
    /// Whether this workspace's sessions may run virtual machines.
    ///
    /// Absent — a new workspace, or a file written before the field existed — means **off**, for the
    /// same reason as [`Workspace::gpu`] and unlike [`Workspace::desktop`]: no workspace has ever had
    /// a VM, so reading an old file as off takes nothing away. A workspace that needs machines is one
    /// an operator switched on (`specs/qemu-vms-specs.md`).
    #[serde(default)]
    pub vm: bool,
    /// Whether this workspace's sessions may run **containers**.
    ///
    /// Absent — a new workspace, or a file written before the field existed — means **off**, like
    /// [`Workspace::gpu`] and [`Workspace::vm`] and unlike [`Workspace::desktop`]: no workspace has ever
    /// run a container, so reading an old file as off takes nothing away. A workspace that needs them is
    /// one an operator switched on (`specs/feature-sandboxed-containers.md` §7.4).
    #[serde(default)]
    pub containers: bool,
    /// The **images this workspace may run**, as the operator wrote them: a digest (`sha256:…`), a
    /// reference (`alpine:3.20`), or a repository wildcard (`ghcr.io/owner/app/*`).
    ///
    /// A reference is stored together with the digest it resolved to **when the rule was written**, and
    /// that is the whole point: a tag that moves must not silently change what a workspace may run, so
    /// the recorded digest stays the one that is granted and the move is reported to the operator
    /// (§7.4). Absent or empty means **nothing is allowed** — the safe default when the switch is turned
    /// on, because an explicit list is a decision.
    // Sent even when it is empty, unlike `env` above: an empty list **is** the answer ("nothing is
    // allowed"), and a client that could not tell "no rules" from "no such field" would have to guess
    // whether the feature is configured at all.
    #[serde(default)]
    pub allowed_images: Vec<AllowedImage>,
    /// Whether this workspace's sessions may **manage the harness's images**: pull, push, build and
    /// remove them in the shared store.
    ///
    /// Off by default, and deliberately a *second* switch: running containers of images the operator
    /// allowed is one thing, and changing what every workspace can run is another. A workspace with
    /// `containers: true` and this off gets a container API that can run and manage **its own**
    /// containers and nothing else (`specs/feature-sandboxed-containers.md` §6.3); one with this on is
    /// an image administrator, and its socket may reach the store.
    #[serde(default)]
    pub image_admin: bool,
    /// Whether this workspace's sessions run **as the operator** — no sandbox at all
    /// (`specs/full-access-specs.md`).
    ///
    /// Stored as the word the settings dialog shows, `disabled` or `enabled`, rather than as a boolean:
    /// the control is a two-value combobox and the file should spell what the operator chose. Absent — a
    /// new workspace, or a file written before the field existed — reads as `disabled`: no workspace has
    /// ever been unconfined, so an upgrade takes nothing away.
    ///
    /// Everything in this record that exists *because* of the sandbox is **superseded** while this is
    /// `enabled`: the desktop, the GPU classes, the machines, the containers and the image store. The
    /// accessors below ([`Workspace::desktop_enabled`], [`Workspace::vm_enabled`], …) are what every
    /// caller must read, so the rule lives in one place; the stored values are kept as they were, so
    /// turning full access off gives the operator back the configuration they had.
    #[serde(default = "full_access_disabled")]
    pub full_access: String,
    /// The **environment variables every command in this workspace is given**, in the order the
    /// operator wrote them.
    ///
    /// A value may name a variable of the *harness process* — `${VAR}` — in which case the command
    /// receives that variable's value, so a deployment's own environment (a proxy, a registry, a
    /// token the operator exported before starting the harness) reaches a workspace's commands without
    /// being written into a file. The rule is [`crate::interpolate`]'s; a name that is not in the
    /// harness's environment expands to nothing, and `$${` is how a literal `${` is written.
    ///
    /// Absent — a new workspace, or a file written before the field existed — means no variables,
    /// which is exactly what such a workspace's commands had.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
}

/// One image a workspace may run (`specs/feature-sandboxed-containers.md` §7.4).
///
/// The plain text the operator wrote, plus the digest a *reference* stood for when the rule was
/// written. A digest rule needs no second field (its text is the digest); a wildcard has none (it is
/// resolved against the catalogue each time, which is what "everything in this repository" means).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedImage {
    /// `sha256:…`, `alpine:3.20`, `ghcr.io/owner/app/*` or `*`.
    pub rule: String,
    /// The digest a reference resolved to when the rule was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// One environment variable a workspace hands to its commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVar {
    /// The variable's name, as a command sees it.
    pub name: String,
    /// Its value: literally, or with `${VAR}` standing for a variable of the harness process.
    pub value: String,
}

/// The names a workspace may not set: the harness's own reserved namespace, and the variables the
/// sandbox decides for itself.
///
/// `SYSTEM_*` is the harness's (a command is *told* its session, home and workspace root, and a
/// workspace does not get to lie about them), and the display variables are the session's screen's:
/// a workspace that could set `DISPLAY` or `WAYLAND_DISPLAY` could point a command at the operator's
/// own desktop, which is the one thing the sandbox exists to prevent (`specs/new-feature-fs-redirection.md`).
pub fn is_reserved_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("SYSTEM_") || matches!(upper.as_str(), "DISPLAY" | "XAUTHORITY" | "XAUTHLOCALHOSTNAME" | "WAYLAND_DISPLAY" | "WAYLAND_SOCKET")
}

/// The two values of [`Workspace::full_access`] (`specs/full-access-specs.md`).
pub const FULL_ACCESS_DISABLED: &str = "disabled";
/// See [`FULL_ACCESS_DISABLED`].
pub const FULL_ACCESS_ENABLED: &str = "enabled";

/// The default for a workspace that does not name it: sandboxed, which is what every workspace has
/// always been.
fn full_access_disabled() -> String {
    FULL_ACCESS_DISABLED.to_string()
}

/// The two words, plus the booleans a caller may send for symmetry with the other switches.
///
/// The record always stores the **word**. A value that is neither is **refused by name**: a typo that
/// silently disabled the sandbox would be a security bug, and one that silently enabled it would be
/// worse.
pub fn parse_full_access(raw: &str) -> Result<String, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "enabled" | "true" | "on" => Ok(FULL_ACCESS_ENABLED.to_string()),
        "disabled" | "false" | "off" => Ok(FULL_ACCESS_DISABLED.to_string()),
        other => Err(format!("'{other}' is not a full-access value: use \"disabled\" or \"enabled\"")),
    }
}

/// The sentence a full-access workspace gets whenever a caller reaches one of the surfaces that only
/// exist **because** of the sandbox (`specs/full-access-specs.md` §1.3).
///
/// It lives here, beside the field whose meaning it explains, because three crates answer with it: the
/// settings write (`harness-httpd`), the container policy (`harness-docker-admin`) and the routes that
/// reach a machine or a screen. One sentence, so the operator meets the same words wherever they ask.
pub fn full_access_refusal(workspace: &str) -> String {
    format!(
        "'{workspace}' has full access: a workspace that runs as you cannot also have machines (or \
         containers, or a screen, or GPU classes) — turn full access off first"
    )
}

impl Workspace {
    /// Whether this workspace runs **as the operator**, with no sandbox at all.
    ///
    /// Anything but `enabled` reads as sandboxed: the fail-closed direction for a hand-edited file. The
    /// API refuses a value it does not know (`parse_full_access`), so a typo never reaches the record.
    pub fn full_access_enabled(&self) -> bool {
        self.full_access.trim().eq_ignore_ascii_case(FULL_ACCESS_ENABLED)
    }

    /// Whether this workspace's sessions get a screen: the switch, minus full access, which has no
    /// screen to show (`specs/full-access-specs.md` §1.3).
    pub fn desktop_enabled(&self) -> bool {
        self.desktop && !self.full_access_enabled()
    }

    /// Whether this workspace's sessions may use the host's GPU devices. Full access needs no class
    /// mechanism — the host's `/dev` is simply there — so the switch is superseded.
    pub fn gpu_enabled(&self) -> bool {
        self.gpu && !self.full_access_enabled()
    }

    /// Whether this workspace's sessions may run virtual machines.
    pub fn vm_enabled(&self) -> bool {
        self.vm && !self.full_access_enabled()
    }

    /// Whether this workspace's sessions may run containers.
    pub fn containers_enabled(&self) -> bool {
        self.containers && !self.full_access_enabled()
    }

    /// Whether this workspace may manage the deployment's image store (`containers` and the second
    /// grant together, as before).
    pub fn image_admin_enabled(&self) -> bool {
        self.containers_enabled() && self.image_admin
    }
}

/// Whether `name` is a variable name a workspace may set: a shell-usable identifier.
pub fn is_env_name(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    characters.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Check the image rules a workspace is being given before they are written.
///
/// The rule's *meaning* is the container feature's business (a digest, a reference, a repository
/// wildcard), and it is parsed there. What is checked here is that the operator wrote something: an
/// empty rule or a half-written digest is a mistake worth a sentence at the moment it is saved rather
/// than a store that quietly grants nothing.
fn validate_allowed_images(images: &[AllowedImage]) -> Result<(), String> {
    for image in images {
        if image.rule.trim().is_empty() {
            return Err("an allowed image needs the rule the operator wrote (a digest, `name:tag`, or `repo/*`)".to_string());
        }
        if let Some(digest) = &image.digest {
            let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
            if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(format!(
                    "'{digest}' is not a sha256 digest: a rule's recorded digest is what the workspace was allowed"
                ));
            }
        }
    }
    Ok(())
}

/// Check a workspace's variable list, answering the operator's sentence when it cannot be used.
///
/// The rules are the ones the front end also applies, and this is the authority: a name that is not
/// an identifier (`PATH` is, `2FA` is not), a name that is already there (two values for one variable
/// is a list that cannot be honoured), and the reserved names above.
fn validate_env(env: &[EnvVar]) -> Result<(), String> {
    let mut seen: Vec<&str> = Vec::new();
    for variable in env {
        if !is_env_name(&variable.name) {
            return Err(format!(
                "'{}' is not a variable name: use letters, digits and underscores, starting with a letter or an underscore",
                variable.name
            ));
        }
        if is_reserved_env_name(&variable.name) {
            return Err(format!("'{}' is the harness's own: a workspace cannot set it", variable.name));
        }
        if seen.contains(&variable.name.as_str()) {
            return Err(format!("'{}' is set twice: a variable has one value", variable.name));
        }
        seen.push(&variable.name);
    }
    Ok(())
}

/// Expand a workspace variable's value: `${NAME}` is a variable of the **harness process**, and
/// `$${` is a literal `${`.
///
/// The rule, in full, because a value is a small language:
///
/// * `${NAME}` becomes the harness's `NAME`, or **nothing** when the harness does not have it (a
///   deployment that did not export it leaves the command without that value rather than failing a
///   whole command over a variable);
/// * `$${` becomes `${` and stops there, so `$${NAME}` reaches the command as the literal text
///   `${NAME}` — which is how an operator writes a template for something else;
/// * everything else is literal, including a lone `$` and a `${` with no closing brace.
pub fn interpolate(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < value.len() {
        // `$${` — the escape, and it consumes the brace it escaped so the name after it is literal.
        if bytes[index] == b'$' && value[index..].starts_with("$${") {
            out.push_str("${");
            index += 3;
            continue;
        }
        if bytes[index] == b'$' && value[index..].starts_with("${") {
            if let Some(end) = value[index + 2..].find('}') {
                let name = &value[index + 2..index + 2 + end];
                if !name.is_empty() && is_env_name(name) {
                    if let Some(found) = lookup(name) {
                        out.push_str(&found);
                    }
                    index += 2 + end + 1;
                    continue;
                }
            }
        }
        // Any other byte, copied as it is (the string is UTF-8 and the scan only ever stops on `$`).
        let character = value[index..].chars().next().expect("a character at index");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The `desktop` a workspace file gets when it does not name one — see [`Workspace::desktop`].
fn desktop_enabled_when_absent() -> bool {
    true
}

/// A single conversation. `messages` is the OpenAI-style transcript the agent
/// consumes (system prompt excluded). `visibility` mirrors the workspace's so a
/// session can be archived (hidden) without being deleted — the on-disk format
/// lists `visibility` as optional and it defaults to `listing`.
///
/// The conversation is **event-sourced**: `events` is the append-only [`Event`]
/// log (the source of truth). On load it is replayed to reconstruct the Surface
/// and derive `messages`; on save both are written so the API/UI keeps working and
/// future appends (with fresh seqs) survive a restart. Sessions persisted before
/// event-sourcing have an empty `events` and migrate lazily ([`Session::migrate`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The uuid of the workspace this session belongs to.
    pub workspace: String,
    /// The session uuid (`session_<uuid>.yaml`).
    pub id: String,
    /// The display name of the session.
    pub name: String,
    /// The last model this session was used with (may be `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The **provider** that model is served by (a `models-settings.yml` provider id).
    ///
    /// A session names both halves of its model route, because a model id alone does not say
    /// *where* to send it: two providers may serve a model with the same id. A session with no
    /// provider — or no model — has not been given a route yet and cannot run a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Creation date (`YYYY-MM-DD`), used for sorting newest-first.
    pub created: String,
    /// The append-only event log — the event-sourced source of truth for the
    /// conversation. Empty for legacy (pre-event-sourcing) sessions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<Event>,
    /// All chat messages in the conversation, in order. Derived from `events` on
    /// load; kept for the API/UI and the legacy `messages`-only on-disk format.
    #[serde(default)]
    pub messages: Vec<Message>,
    /// `listing` (shown) or `archived` (hidden). Defaults to `listing`.
    #[serde(rename = "visibility", default = "default_visibility")]
    pub visibility: String,
}

impl Session {
    /// Build a session record from an event log, deriving the transcript from it.
    ///
    /// `messages` is the derived view (`EventLog::resolve`); `events` is the durable
    /// source of truth. Used when constructing a session around a live event log.
    pub fn from_log(id: &str, workspace: &str, name: &str, model: Option<String>, events: Vec<Event>) -> Self {
        let messages = EventLog::from_events(&events).resolve();
        Session {
            workspace: workspace.to_string(),
            id: id.to_string(),
            name: name.to_string(),
            model,
            provider: None,
            created: today(),
            events,
            messages,
            visibility: default_visibility(),
        }
    }

    /// The derived transcript (system prompt excluded), recomputed from the event
    /// log. A legacy session with no `events` keeps its stored `messages` so the
    /// conversation is never lost before migration.
    pub fn derived_messages(&self) -> Vec<Message> {
        if self.events.is_empty() {
            self.messages.clone()
        } else {
            EventLog::from_events(&self.events).resolve()
        }
    }

    /// Migrate a legacy (no-event-log) session into the event-sourced format by
    /// rebuilding an equivalent log from its transcript.
    ///
    /// Returns `true` when a migration happened. A transcript that only carries
    /// user / assistant / tool nodes maps cleanly; the compacted-summary `<...>`
    /// wrapper already baked into a pre-compaction transcript is re-emitted verbatim
    /// as a plain user node — the conversation content is preserved exactly, only the
    /// pre-compaction shadowing history (unrecoverable from a flat transcript) is lost.
    pub fn migrate(&mut self) -> bool {
        if !self.events.is_empty() || self.messages.is_empty() {
            return false;
        }
        let mut log = EventLog::new();
        for message in &self.messages {
            match message.role.as_str() {
                "user" => {
                    let _ = log.append_user(message.content.clone().unwrap_or_default());
                }
                "assistant" => {
                    let _ = log.append_assistant(message.content.clone(), message.tool_calls.clone());
                }
                "tool" => {
                    let id = message.tool_call_id.clone().unwrap_or_default();
                    let _ = log.append_tool_result(id, message.content.clone().unwrap_or_default());
                }
                _ => {}
            }
        }
        self.events = log.events().to_vec();
        true
    }
}

/// Re-sequence an event log onto a fresh contiguous namespace (`0..N-1` in append
/// order), remapping every shadowing reference so the log replays identically.
///
/// Used when forking a session: the fork must not share sequence numbers with the
/// original, but `CompactionSummary::range` and `CompactionPrune::shadowed_seq`
/// point at sibling seqs that must remain valid. Each old seq maps to its new
/// index; the references are remapped, then every event is given its new seq.
fn resequence(events: &[Event]) -> Vec<Event> {
    let mut old_to_new: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
    for (index, event) in events.iter().enumerate() {
        old_to_new.insert(event.seq(), index as u64);
    }
    let mut events: Vec<Event> = events.to_vec();
    for event in events.iter_mut() {
        match event {
            Event::CompactionSummary { summary, .. } => {
                summary.range = (old_to_new[&summary.range.0], old_to_new[&summary.range.1]);
            }
            Event::CompactionPrune { shadowed_seq, .. } => {
                *shadowed_seq = old_to_new[shadowed_seq];
            }
            _ => {}
        }
        event.set_seq(old_to_new[&event.seq()]);
    }
    events
}

/// One entry returned by [`list_directory`]: a **subdirectory** of the directory being
/// browsed.
///
/// Directories only, and never a hidden one: the listing backs the workspace picker, and a
/// workspace root is a visible directory (a file, or `.git`, could only ever be a wrong choice).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    /// The absolute (or as-supplied) path of the entry.
    pub path: String,
    /// The entry's file name.
    pub name: String,
}

/// One **browse** of a path for the workspace picker: either the contents of a directory, or the
/// siblings that *complete* what the operator has typed so far.
///
/// The picker's input is a path being typed, not a directory being opened, so a path that is not
/// (yet) a directory is still worth answering: `/home/me/proj` should offer `/home/me/project` and
/// `/home/me/projects` rather than an empty box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirBrowse {
    /// The directory whose children are listed: the typed path itself when it is a directory,
    /// otherwise its parent.
    pub path: String,
    /// The incomplete name the children were filtered by (`None` when `path` itself is a
    /// directory and the listing is simply its contents).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Whether the **typed** path is a directory (so the listing is its contents).
    pub is_directory: bool,
    /// Whether the **typed** path exists at all. A file exists and is not a directory: the picker
    /// must not offer to create what is already there.
    pub exists: bool,
    /// The matching subdirectories, by name.
    pub entries: Vec<DirEntry>,
}

/// Whether a path's last component is hidden, i.e. starts with a dot.
///
/// This is the Unix convention (and the one every file browser shows), and it is what keeps
/// `.git`, `.venv`, `.config` and friends out of the workspace picker's listing.
pub fn is_hidden(path: &std::path::Path) -> bool {
    path.file_name().map(|name| name.to_string_lossy().starts_with('.')).unwrap_or(false)
}

/// The file (under the database root) that holds the per-model settings.
pub const MODEL_SETTINGS_FILE: &str = "models-settings.yml";

/// The file (under the database root) that holds the global path restrictions.
pub const PATH_RESTRICTIONS_FILE: &str = "path-restrictions.yml";

/// The file (under the database root) that holds the operator's custom system prompt.
pub const SYSTEM_PROMPT_FILE: &str = "system-prompt.yml";

/// The file (under the database root) that holds the audio-transcriber settings.
pub const TRANSCRIBER_SETTINGS_FILE: &str = "transcriber-settings.yml";

/// The local whisper.cpp server the project is developed against.
pub const DEFAULT_TRANSCRIBER_URL: &str = "http://127.0.0.1:1929";

/// The directory (under the database root) that holds the approved skills library.
pub const SKILLS_DIR: &str = "skills";
/// The directory (under the database root) that holds the agent's unapproved proposals.
pub const PENDING_SKILLS_DIR: &str = "pending-skills";
/// The file (under the database root) that holds the enablement of the skill library.
pub const SKILLS_SETTINGS_FILE: &str = "skills-settings.yml";
/// The instruction document at the root of a skill directory bundle.
pub const SKILL_DOCUMENT: &str = "SKILL.md";

/// Which skills are switched on, as persisted in [`SKILLS_SETTINGS_FILE`].
///
/// The library is **global**: there is one of these for the whole deployment, and a skill in
/// it is available to every session whatever workspace that session works in. A skill that is
/// not listed is still on disk — it is just invisible to the agent (excluded from the catalog,
/// and refused by the loader).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsSettings {
    /// The names enabled for every session.
    #[serde(default)]
    pub enabled: BTreeSet<String>,
}

/// The file (under the database root) that holds the MCP server declarations.
pub const MCP_SERVERS_FILE: &str = "mcp-servers.yml";
/// The directory (under the database root) where bridged image attachments are stored.
pub const MCP_ATTACHMENTS_DIR: &str = "mcp-attachments";
/// The directory (under the database root) where **uploaded** image attachments are stored: the
/// images a user attaches to a message. Separate from [`MCP_ATTACHMENTS_DIR`] because they are a
/// different provenance (a person's upload, not a tool's output), and each keeps its own scope
/// per session.
pub const ATTACHMENTS_DIR: &str = "attachments";

/// One **declared MCP server**, as persisted in [`MCP_SERVERS_FILE`].
///
/// This is the operator's declaration, not a live connection: `harness-mcp` validates it,
/// launches or dials it, and reports what it found. Keeping the declaration here — and only
/// here — is what makes the bridge's configuration an ordinary operator setting (a YAML file
/// beside `models-settings.yml`), never a runtime-private cache.
///
/// Every field is permissive on purpose: an entry the runtime cannot use is reported *with
/// its reason* in the MCP tab and by the API, while the entries around it keep working. Only
/// a structurally broken file is an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    /// Stable identity of this entry (what the API addresses, and what a status is keyed by).
    pub id: String,
    /// The namespace its tools are published under (`mcp__<serverName>__<tool>`).
    pub server_name: String,
    /// Whether the harness should connect to it at all. A disabled entry is stored, shown and
    /// never launched — the same governance the Skills tab gives a skill.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `stdio` or `streamable-http` (kept as text here; `harness-mcp` parses and validates it
    /// so one typo cannot take the whole file down).
    #[serde(default)]
    pub transport: String,
    /// The executable to launch (`stdio`). Never run through a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Its arguments, passed as an array.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// The working directory to launch it in. Empty means the session's workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Variables merged onto the scrubbed baseline environment (`stdio`). Values may be
    /// `${VAR}` references into the harness's own environment, so a token need not be written
    /// to this file to be usable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The endpoint URL (`streamable-http`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Headers sent with every HTTP request. Values may be `${VAR}` references, like `env`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Deadline for one tool call, in milliseconds.
    #[serde(default = "default_tool_call_timeout_ms")]
    pub tool_call_timeout_ms: u64,
    /// When true, a server that cannot be reached at boot aborts harness startup instead of
    /// being reported as failed in the tab.
    #[serde(default)]
    pub fail_on_startup_error: bool,
    /// The reconnect policy applied when the connection drops.
    #[serde(default)]
    pub reconnect: McpReconnectConfig,
}

/// The reconnect policy of one MCP server (spec §5, phase 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpReconnectConfig {
    /// Whether a dropped connection is retried at all.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The backoff before the first retry.
    #[serde(default = "default_reconnect_initial_delay_ms")]
    pub initial_delay_ms: u64,
    /// The ceiling the (doubling) backoff grows to.
    #[serde(default = "default_reconnect_max_delay_ms")]
    pub max_delay_ms: u64,
    /// How many consecutive failures are tolerated before the server is given up on.
    #[serde(default = "default_reconnect_max_attempts")]
    pub max_attempts: u32,
}

impl Default for McpReconnectConfig {
    fn default() -> Self {
        McpReconnectConfig {
            enabled: true,
            initial_delay_ms: default_reconnect_initial_delay_ms(),
            max_delay_ms: default_reconnect_max_delay_ms(),
            max_attempts: default_reconnect_max_attempts(),
        }
    }
}

/// The whole MCP declaration, as persisted in [`MCP_SERVERS_FILE`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServers {
    /// The declared servers, in the order they were added.
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

fn default_true() -> bool {
    true
}

fn default_tool_call_timeout_ms() -> u64 {
    60_000
}

fn default_reconnect_initial_delay_ms() -> u64 {
    500
}

fn default_reconnect_max_delay_ms() -> u64 {
    30_000
}

fn default_reconnect_max_attempts() -> u32 {
    10
}

/// An agent's **unapproved** skill proposal, as persisted in
/// `<database root>/pending-skills/<name>.yml`.
///
/// It is a *staging* record: the runtime never catalogues it, and the loader refuses it
/// until a human promotes it into `skills/` (spec §4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSkill {
    /// The proposed identifier (kebab-case).
    pub name: String,
    /// The proposed catalog summary.
    pub description: String,
    /// The proposed selection heuristics.
    #[serde(default, rename = "whenToUse", skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    /// The proposed procedural instructions (markdown).
    #[serde(default)]
    pub instructions: String,
    /// Why the agent thinks this is worth keeping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    /// When the proposal was staged, for the review card.
    #[serde(default)]
    pub generated: String,
}

/// One skill file discovered on disk: its name, its path, and whether it is a directory
/// bundle (`skills/<name>/SKILL.md`) or a flat document (`skills/<name>.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDocument {
    /// The skill's identifier (the directory name, or the flat file's stem).
    pub name: String,
    /// The document to read.
    pub path: PathBuf,
    /// Whether the skill is a directory bundle.
    pub bundle: bool,
}

/// The operator's custom system prompt, as persisted in [`SYSTEM_PROMPT_FILE`].
///
/// `None` — a missing file, or a blank prompt — means "use the built-in default", which is
/// also what the settings modal's *Reset to default* restores (by deleting the file).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptSetting {
    /// The prompt text, when the operator set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// The operator's audio-transcriber settings, as persisted in [`TRANSCRIBER_SETTINGS_FILE`].
///
/// The harness forwards each recording to the configured whisper.cpp server; it never stores
/// the audio itself. `enabled` is the settings modal's switch for the hold-to-record button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriberSettings {
    /// Whether the hold-to-record control is offered (and the proxy accepts audio).
    pub enabled: bool,
    /// The whisper.cpp server base URL. The harness posts to `<url>/inference`.
    pub url: String,
}

impl Default for TranscriberSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            url: DEFAULT_TRANSCRIBER_URL.to_string(),
        }
    }
}

/// The operator's global path policy as persisted in [`PATH_RESTRICTIONS_FILE`].
///
/// Stored as plain strings so the persistence layer does not depend on the sandbox
/// crate; `harness-httpd` converts it to/from `harness_sandbox::PathPolicy`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRestrictions {
    /// Paths the agent may never access (read or write), whatever else allows them.
    #[serde(default)]
    pub blocked: Vec<String>,
    /// Extra roots outside a session's workspace the agent may read (and execute).
    #[serde(default)]
    pub allow_read: Vec<String>,
    /// Force allow-list mode even with an empty block list.
    #[serde(default)]
    pub allow_list_only: bool,
}

impl PathRestrictions {
    /// Whether any restriction is configured (an empty document is the default policy).
    pub fn is_empty(&self) -> bool {
        self.blocked.is_empty() && self.allow_read.is_empty() && !self.allow_list_only
    }
}

/// One **provider**: an OpenAI-compatible endpoint the harness can talk to.
///
/// A provider is the operator's declaration of *where* models live and *how* to authenticate: the
/// base URL of its OpenAI-compatible API (the part before `/chat/completions`, e.g.
/// `http://127.0.0.1:1234/v1`) and, when the endpoint wants one, an API key.
///
/// The key is normally a `${ENV_VAR}` **reference**, expanded from the harness's own environment
/// when a request is built — exactly as `mcp-servers.yml` expands a header — so the secret itself
/// never has to be written to disk, never reaches the browser, and never reaches the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provider {
    /// Stable identity of this provider (what the API addresses, and what a model names).
    pub id: String,
    /// The human name the picker shows. A blank name falls back to [`Provider::label`]'s id.
    #[serde(default)]
    pub name: String,
    /// The OpenAI-compatible API root, e.g. `http://127.0.0.1:1234/v1`.
    pub base_url: String,
    /// The API key, or a `${ENV_VAR}` reference to expand at request time. `None`/blank means the
    /// endpoint is unauthenticated — which a local llama.cpp typically is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

impl Provider {
    /// The label the picker shows: the name when it has one, else the id.
    pub fn label(&self) -> &str {
        if self.name.trim().is_empty() { &self.id } else { &self.name }
    }
}

/// One saved model's settings, as stored in [`MODEL_SETTINGS_FILE`].
///
/// A model belongs to exactly **one** [`Provider`]: `provider` + `id` is the key, because two
/// providers may serve a model with the same id and their settings need not agree. The operator
/// supplies what an OpenAI-compatible `/v1/models` response often omits: the context window and
/// whether the route accepts image input. Both are optional so a partial entry is valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSetting {
    /// The provider that serves this model (a [`Provider::id`]).
    pub provider: String,
    /// The model id the settings apply to (e.g. `gpt-4o`).
    pub id: String,
    /// The context window in tokens, when the operator set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    /// Whether the model accepts image input, when the operator set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
}

impl ModelSetting {
    /// A setting for `id` on `provider` with everything unset.
    pub fn new(provider: impl Into<String>, id: impl Into<String>) -> Self {
        ModelSetting { provider: provider.into(), id: id.into(), context_length: None, vision: None }
    }
}

/// The whole `models-settings.yml` document: the declared providers, and one entry per configured
/// model. Both halves live in the one file because a model is meaningless without the provider
/// that serves it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSettings {
    /// The declared providers, in insertion order.
    #[serde(default)]
    pub providers: Vec<Provider>,
    /// The saved per-model entries, in insertion order.
    #[serde(default)]
    pub models: Vec<ModelSetting>,
}

impl ModelSettings {
    /// The provider with `id`, if it is declared.
    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.id == id)
    }

    /// The entry for (`provider`, `id`), if any.
    pub fn get(&self, provider: &str, id: &str) -> Option<&ModelSetting> {
        self.models.iter().find(|m| m.provider == provider && m.id == id)
    }

    /// The saved context window for (`provider`, `id`), if any.
    pub fn context_length(&self, provider: &str, id: &str) -> Option<u64> {
        self.get(provider, id).and_then(|m| m.context_length)
    }

    /// The saved vision capability for (`provider`, `id`), if any.
    pub fn vision(&self, provider: &str, id: &str) -> Option<bool> {
        self.get(provider, id).and_then(|m| m.vision)
    }

    /// The entries saved for `provider`, in insertion order.
    pub fn models_for(&self, provider: &str) -> Vec<&ModelSetting> {
        self.models.iter().filter(|m| m.provider == provider).collect()
    }
}

/// A handle to the persistence rooted at `database-dir`.
///
/// Build one with [`Database::new`]; the directory is created if missing. Every
/// method returns a [`DatabaseError`] so a caller can distinguish "no such
/// workspace" from a real I/O failure.
#[derive(Debug, Clone)]
pub struct Database {
    root: PathBuf,
}

impl Database {
    /// Open (creating if necessary) the database rooted at `root`.
    ///
    /// The root is made **absolute** (and its `.`/`..` collapsed), exactly as a workspace path is:
    /// everything derived from it is handed to processes whose working directory is not ours — the
    /// sandbox wrapper runs in the session's workspace — so a relative root would name one place to
    /// us and another, usually missing, one to them. `--database-dir temp/harness-db` used to make
    /// every session's private `/tmp` a relative path, and every command in a session whose screen
    /// was up then failed with `refusing to run 'bash': the session directory … does not exist`.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, DatabaseError> {
        let root = PathBuf::from(normalize_path(&root.into().to_string_lossy()));
        fs::create_dir_all(&root)?;
        Ok(Database { root })
    }

    /// The root directory this database lives in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    // --- Workspace files ---------------------------------------------------

    /// The path of a workspace's own file: `database-dir/workspace_<id>.yaml`.
    fn workspace_file(&self, id: &str) -> PathBuf {
        self.root.join(format!("workspace_{id}.yaml"))
    }

    /// The directory that holds a workspace's session files:
    /// `database-dir/<workspace_id>/`.
    fn workspace_dir(&self, workspace_id: &str) -> PathBuf {
        self.root.join(workspace_id)
    }

    /// All workspaces, newest first (by creation date, then last write).
    ///
    /// **Archived ones are left out**: that is what `visibility: archived` means, and the panel is the
    /// caller. The deployment's own lookups use [`list_workspaces_with_archived`](Self::list_workspaces_with_archived),
    /// because the **reserved admin workspace** is archived *precisely so it is not the operator's list*
    /// and still has to be found by the admin surface.
    pub fn list_workspaces(&self) -> Result<Vec<Workspace>, DatabaseError> {
        self.list_workspaces_where(false)
    }

    /// Every workspace, archived ones included.
    pub fn list_workspaces_with_archived(&self) -> Result<Vec<Workspace>, DatabaseError> {
        self.list_workspaces_where(true)
    }

    fn list_workspaces_where(&self, include_archived: bool) -> Result<Vec<Workspace>, DatabaseError> {
        let mut entries: Vec<(SystemTime, Workspace)> = Vec::new();
        let Ok(rd) = fs::read_dir(&self.root) else {
            return Ok(Vec::new());
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let is_ws = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.starts_with("workspace_") && n.ends_with(".yaml"))
                .unwrap_or(false);
            if !is_ws {
                continue;
            }
            let modified = fs::metadata(&path)?.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let ws: Workspace = self.read_yaml(&path)?;
            // Archived workspaces stay on disk but are hidden from the panel — unless the caller is the
            // deployment asking for all of them (the reserved admin workspace is archived and still
            // has to be reachable).
            if !include_archived && ws.visibility == VISIBILITY_ARCHIVED {
                continue;
            }
            entries.push((modified, ws));
        }
        entries.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.created.cmp(&a.1.created))
                // …and a **deterministic** last tiebreak. Two files written in the same tick — the whole
                // suite runs in parallel and a filesystem's mtime is finer than the `created` stamp the file
                // carries — used to come back in whatever order the directory handed them out, so a listing
                // could change between two reads of an unchanged directory (measured: a flaky "newest first"
                // test under load). The id is always there.
                .then_with(|| b.1.id.cmp(&a.1.id))
        });
        Ok(entries.into_iter().map(|(_, w)| w).collect())
    }

    /// Create a workspace, writing `database-dir/workspace_<id>.yaml` and its
    /// session directory. The id is a fresh random uuid.
    pub fn create_workspace(&self, name: &str, path: &str) -> Result<Workspace, DatabaseError> {
        self.create_workspace_with_root(name, path, false)
    }

    /// Create a workspace, optionally creating its root directory first.
    ///
    /// `create_root` is the operator's *confirmation*: the picker asks before making a directory
    /// that was not there, and only then is this called with `true`. A path that exists as a
    /// **file** is refused either way — a workspace root must be a directory — while a path that
    /// does not exist is still recorded when `create_root` is `false` (the API has always allowed
    /// a root that is not there yet; it is the picker that used to hide the difference).
    pub fn create_workspace_with_root(&self, name: &str, path: &str, create_root: bool) -> Result<Workspace, DatabaseError> {
        if create_root {
            let root = PathBuf::from(normalize_path(path));
            if root.exists() && !root.is_dir() {
                return Err(DatabaseError::NotADirectory(root));
            }
            if !root.exists() {
                fs::create_dir_all(&root)?;
                harness_log::info("harness-database", format!("created workspace root {}", root.to_string_lossy()));
            }
        }
        let workspace = Workspace {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            visibility: default_visibility(),
            created: today(),
            path: normalize_path(path),
            // Off, like the GPU and machine switches and unlike the desktop: nothing has ever run a
            // container in a new workspace, so there is nothing to take away by defaulting to off.
            containers: false,
            // And nothing is allowed until an operator says so: an explicit list is the decision.
            allowed_images: Vec::new(),
            // Nor may a new workspace manage the shared images: running an allowed image and changing
            // what every workspace can run are different powers, and the second is opt-in.
            image_admin: false,
            // Sandboxed, like every workspace that has ever run: full access is a thing an operator
            // turns on deliberately, from the settings dialog.
            full_access: full_access_disabled(),
            // Off for a new workspace: a desktop is something an operator turns on for the
            // workspaces that need one, not something every workspace pays for.
            desktop: false,
            // No resolution named: the deployment's default, until an operator picks another in the
            // workspace's settings.
            desktop_geometry: None,
            // No GPU: a device is something an operator grants a workspace on purpose, per
            // `specs/works-gpu-access-specs.md`.
            gpu: false,
            // No VMs: machines are something an operator turns on for the workspaces that need
            // them, per `specs/qemu-vms-specs.md`.
            vm: false,
            // No variables: the commands of a new workspace inherit what the harness has, and an
            // operator adds what this workspace needs in its settings.
            env: Vec::new(),
        };
        // Create the session directory eagerly so the folder exists immediately.
        fs::create_dir_all(self.workspace_dir(&workspace.id))?;
        self.write_yaml(&self.workspace_file(&workspace.id), &workspace)?;
        harness_log::info(
            "harness-database",
            format!("created workspace '{}' ({})", workspace.name, workspace.id),
        );
        Ok(workspace)
    }

    /// Rename a workspace. Fails if it does not exist.
    pub fn rename_workspace(&self, id: &str, name: &str) -> Result<(), DatabaseError> {
        self.configure_workspace(id, Some(name), None, None, None, None, None, None, None, None, None).map(|_| ())
    }

    /// Configure a workspace: its name, whether it has a desktop, and the desktop's resolution.
    ///
    /// One write and one place: the front end's settings dialog sends whichever fields the operator
    /// changed, and a field it omits is left as it is.
    #[allow(clippy::too_many_arguments)]
    pub fn configure_workspace(
        &self,
        id: &str,
        name: Option<&str>,
        desktop: Option<bool>,
        desktop_geometry: Option<&str>,
        gpu: Option<bool>,
        vm: Option<bool>,
        containers: Option<bool>,
        allowed_images: Option<Vec<AllowedImage>>,
        image_admin: Option<bool>,
        env: Option<Vec<EnvVar>>,
        full_access: Option<&str>,
    ) -> Result<Workspace, DatabaseError> {
        let mut ws = self.get_workspace(id)?;
        if let Some(full_access) = full_access {
            // Validated here too, not only at the API: this file is what every other reader trusts, and
            // a value that silently disabled the sandbox is the one failure this field cannot have
            // (`specs/full-access-specs.md` §1.1).
            ws.full_access = parse_full_access(full_access).map_err(DatabaseError::Invalid)?;
        }
        if let Some(name) = name {
            ws.name = name.to_string();
        }
        if let Some(desktop) = desktop {
            ws.desktop = desktop;
        }
        if let Some(geometry) = desktop_geometry {
            ws.desktop_geometry = Some(geometry.to_string());
        }
        if let Some(gpu) = gpu {
            ws.gpu = gpu;
        }
        if let Some(vm) = vm {
            ws.vm = vm;
        }
        if let Some(containers) = containers {
            ws.containers = containers;
        }
        if let Some(image_admin) = image_admin {
            ws.image_admin = image_admin;
        }
        if let Some(allowed_images) = allowed_images {
            validate_allowed_images(&allowed_images).map_err(DatabaseError::Invalid)?;
            ws.allowed_images = allowed_images;
        }
        if let Some(env) = env {
            validate_env(&env).map_err(DatabaseError::Invalid)?;
            ws.env = env;
        }
        self.write_yaml(&self.workspace_file(id), &ws)?;
        harness_log::info(
            "harness-database",
            format!(
                "configured workspace '{}' (desktop: {}, resolution: {}, gpu: {}, vm: {})",
                ws.name,
                ws.desktop,
                ws.desktop_geometry.as_deref().unwrap_or("default"),
                ws.gpu,
                ws.vm,
            ),
        );
        if !ws.env.is_empty() {
            harness_log::info(
                "harness-database",
                format!("workspace '{}' hands its commands {} variable(s)", ws.name, ws.env.len()),
            );
        }
        Ok(ws)
    }

    /// Change a workspace's visibility (`listing` / `archived`).
    pub fn set_workspace_visibility(&self, id: &str, visibility: &str) -> Result<(), DatabaseError> {
        let mut ws = self.get_workspace(id)?;
        ws.visibility = visibility.to_string();
        self.write_yaml(&self.workspace_file(id), &ws)?;
        Ok(())
    }

    /// Delete a workspace **and every session under it**: remove its file and
    /// its whole directory. Fails if the workspace does not exist.
    pub fn delete_workspace(&self, id: &str) -> Result<(), DatabaseError> {
        // Confirm it exists first (so we do not error after deleting).
        self.get_workspace(id)?;
        let dir = self.workspace_dir(id);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        let _ = fs::remove_file(self.workspace_file(id));
        harness_log::info("harness-database", format!("deleted workspace {id}"));
        Ok(())
    }

    /// The workspace with this id (the read every caller needs, including the hub's desktop gate).
    pub fn get_workspace(&self, id: &str) -> Result<Workspace, DatabaseError> {
        let path = self.workspace_file(id);
        if !path.exists() {
            return Err(DatabaseError::WorkspaceNotFound(id.to_string()));
        }
        self.read_yaml(&path)
    }

    // --- Session files -----------------------------------------------------

    /// The path of a session file: `database-dir/<wp_uuid>/session_<id>.yaml`.
    fn session_file(&self, workspace_id: &str, id: &str) -> PathBuf {
        self.workspace_dir(workspace_id).join(format!("session_{id}.yaml"))
    }

    /// All sessions of a workspace, newest first (creation date, then last write).
    pub fn list_sessions(&self, workspace_id: &str) -> Result<Vec<Session>, DatabaseError> {
        let dir = self.workspace_dir(workspace_id);
        let mut entries: Vec<(SystemTime, Session)> = Vec::new();
        let Ok(rd) = fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let is_session = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.starts_with("session_") && n.ends_with(".yaml"))
                .unwrap_or(false);
            if !is_session {
                continue;
            }
            let modified = fs::metadata(&path)?.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let session: Session = self.read_yaml(&path)?;
            // Archived sessions stay on disk but are hidden from the panel.
            if session.visibility == VISIBILITY_ARCHIVED {
                continue;
            }
            entries.push((modified, session));
        }
        entries.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.created.cmp(&a.1.created))
                // …and a **deterministic** last tiebreak. Two files written in the same tick — the whole
                // suite runs in parallel and a filesystem's mtime is finer than the `created` stamp the file
                // carries — used to come back in whatever order the directory handed them out, so a listing
                // could change between two reads of an unchanged directory (measured: a flaky "newest first"
                // test under load). The id is always there.
                .then_with(|| b.1.id.cmp(&a.1.id))
        });
        Ok(entries.into_iter().map(|(_, s)| s).collect())
    }

    /// Create a session for a workspace, writing its file. The id is a fresh
    /// random uuid and `messages` starts empty.
    pub fn create_session(&self, workspace_id: &str, name: &str) -> Result<Session, DatabaseError> {
        // Fails loudly if the workspace was deleted out from under us.
        self.get_workspace(workspace_id)?;
        let session = Session {
            workspace: workspace_id.to_string(),
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            model: None,
            provider: None,
            created: today(),
            events: Vec::new(),
            messages: Vec::new(),
            visibility: default_visibility(),
        };
        fs::create_dir_all(self.workspace_dir(workspace_id))?;
        self.write_yaml(&self.session_file(workspace_id, &session.id), &session)?;
        harness_log::info(
            "harness-database",
            format!("created session '{}' in workspace {}", session.name, session.workspace),
        );
        Ok(session)
    }

    /// Persist a session, creating or overwriting its file (upsert).
    pub fn save_session(&self, session: &Session) -> Result<(), DatabaseError> {
        self.get_workspace(&session.workspace)?;
        fs::create_dir_all(self.workspace_dir(&session.workspace))?;
        self.write_yaml(&self.session_file(&session.workspace, &session.id), session)?;
        Ok(())
    }

    /// Load a single session by id. Search fails if the session file does not
    /// exist; the session is located under its recorded workspace.
    pub fn load_session(&self, session_id: &str) -> Result<Option<Session>, DatabaseError> {
        // The session records its own workspace, so we can go straight to the
        // file; fall back to a workspace-wide search if needed.
        if let Some(session) = self.try_load_session_file(&self.session_file_for_id(session_id)) {
            return Ok(Some(session));
        }
        // Without a known workspace, search every workspace's directory.
        for ws in self.list_workspaces()? {
            if let Some(session) = self.try_load_session_file(&self.session_file(&ws.id, session_id)) {
                return Ok(Some(session));
            }
        }
        Ok(None)
    }

    fn session_file_for_id(&self, session_id: &str) -> PathBuf {
        // Unknown which workspace; a best-effort path (may not exist yet).
        self.root.join(format!("__pending__/session_{session_id}.yaml"))
    }

    fn try_load_session_file(&self, path: &Path) -> Option<Session> {
        if path.exists() {
            let mut session: Session = self.read_yaml(path).ok()?;
            // Re-derive the transcript from the durable event log, migrating any
            // legacy (no-event-log) session in place so the source of truth is
            // written on the next save. Replay-determinism ([Invariant #1]) means
            // this round-trip preserves the exact Surface the conversation had.
            session.migrate();
            session.messages = session.derived_messages();
            Some(session)
        } else {
            None
        }
    }

    /// Delete one session: its file, and the attachments it stored.
    ///
    /// Returns whether there was anything to delete — an id that is already gone is not an error,
    /// because "it is not there any more" is the outcome the caller asked for. The session file
    /// records its own workspace, so nothing has to be scanned to find it.
    pub fn delete_session(&self, id: &str) -> Result<bool, DatabaseError> {
        let Some(session) = self.load_session(id)? else {
            return Ok(false);
        };
        let path = self.session_file(&session.workspace, id);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        // The uploaded images belong to this conversation alone (content-addressed inside a
        // per-session directory), so they go with it rather than leaking on disk.
        let attachments = self.attachments_dir().join(id);
        if attachments.exists() {
            fs::remove_dir_all(&attachments)?;
        }
        harness_log::info("harness-database", format!("deleted session {id}"));
        Ok(true)
    }

    /// Rename a session. Fails if the session does not exist.
    pub fn rename_session(&self, id: &str, name: &str) -> Result<(), DatabaseError> {
        let mut session = self.get_session(id)?;
        session.name = name.to_string();
        self.persist(&session)?;
        Ok(())
    }

    /// Archive a session (hide it from the list, keep its file). Fails if the
    /// session does not exist.
    pub fn archive_session(&self, id: &str) -> Result<(), DatabaseError> {
        let mut session = self.get_session(id)?;
        session.visibility = VISIBILITY_ARCHIVED.to_string();
        self.persist(&session)?;
        Ok(())
    }

    /// Un-archive (re-list) a session. Fails if the session does not exist.
    pub fn unarchive_session(&self, id: &str) -> Result<(), DatabaseError> {
        let mut session = self.get_session(id)?;
        session.visibility = default_visibility();
        self.persist(&session)?;
        Ok(())
    }

    /// Fork a session: copy its event log into a brand-new session sharing the
    /// same workspace but with its own id and name. Returns the new session.
    ///
    /// The event log is re-sequenced onto a fresh contiguous namespace so the fork
    /// never shares sequence numbers with the original; the shadowing references
    /// are remapped so the fork replays identically ([`resequence`]). The derived
    /// transcript is recomputed from the forked log.
    pub fn fork_session(&self, id: &str, new_name: &str) -> Result<Session, DatabaseError> {
        let original = self.get_session(id)?;
        // Migrate any legacy session first so its transcript becomes a real log.
        let mut original = original;
        original.migrate();
        let events = resequence(&original.events);
        let forked = Session::from_log(
            &uuid::Uuid::new_v4().to_string(),
            &original.workspace,
            new_name,
            original.model.clone(),
            events,
        );
        self.write_yaml(&self.session_file(&forked.workspace, &forked.id), &forked)?;
        harness_log::info(
            "harness-database",
            format!("forked session '{}' into '{}'", original.name, forked.name),
        );
        Ok(forked)
    }

    fn get_session(&self, id: &str) -> Result<Session, DatabaseError> {
        match self.load_session(id)? {
            Some(session) => Ok(session),
            None => Err(DatabaseError::SessionNotFound(id.to_string())),
        }
    }

    fn persist(&self, session: &Session) -> Result<(), DatabaseError> {
        self.get_workspace(&session.workspace)?;
        fs::create_dir_all(self.workspace_dir(&session.workspace))?;
        self.write_yaml(&self.session_file(&session.workspace, &session.id), session)?;
        Ok(())
    }

    // --- Filesystem picker -------------------------------------------------

    /// List the immediate **visible subdirectories** of `path`, by name, so the front end can
    /// let the user pick a workspace root. Fails if `path` is not a readable directory.
    ///
    /// Two things are left out, both deliberately: files (a workspace root is a directory, so a
    /// file could only ever be a wrong choice) and **hidden** directories ([`is_hidden`]).
    pub fn list_directory(path: &str) -> Result<Vec<DirEntry>, DatabaseError> {
        Self::list_directories(path, false)
    }

    /// The visible subdirectories of `path`, optionally including the hidden ones.
    fn list_directories(path: &str, include_hidden: bool) -> Result<Vec<DirEntry>, DatabaseError> {
        let p = Path::new(path);
        if !p.is_dir() {
            return Err(DatabaseError::NotADirectory(p.to_path_buf()));
        }
        let mut entries: Vec<DirEntry> = Vec::new();
        for child in fs::read_dir(p)? {
            let child = child?;
            let fp = child.path();
            // Directories only — a workspace root is a directory, so files are noise the
            // picker should never have to render or the user to mis-click.
            if !fp.is_dir() {
                continue;
            }
            // **Hidden directories are not offered either.** They are the directories whose
            // name starts with a dot — `.git`, `.config`, `.venv`, `.cache` — and they are
            // never what someone means by "the project directory": a workspace rooted in one
            // hides the project it belongs to, confuses every path the agent resolves, and is
            // a click away from being picked by accident. The operator can still type such a
            // path by hand; this listing just does not suggest one. (A *typed* prefix that
            // itself starts with a dot is the operator asking for one — see `browse_directory`.)
            if !include_hidden && is_hidden(&fp) {
                continue;
            }
            entries.push(DirEntry {
                path: fp.to_string_lossy().to_string(),
                name: fp.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    /// Browse `path` for the workspace picker: the directory's contents, or the siblings that
    /// complete an incomplete last component.
    ///
    /// * a directory → its visible subdirectories, `is_directory: true`, no prefix;
    /// * anything else → the **parent's** visible subdirectories whose name starts with the
    ///   incomplete last component (`/home/me/proj` → `/home/me/project`, `/home/me/projects`),
    ///   which is what makes a half-typed path useful instead of an empty list. A prefix that
    ///   starts with a dot asks for hidden matches too;
    /// * neither → `NotADirectory`, which the API reports in band.
    ///
    /// An empty path is the filesystem root, so the picker opens on something listable rather than
    /// nothing.
    pub fn browse_directory(path: &str) -> Result<DirBrowse, DatabaseError> {
        let requested = path.trim();
        let requested = if requested.is_empty() { "/" } else { requested };
        // A trailing separator means "this directory", not an incomplete name (`/home/me/` must
        // list `/home/me`, not suggest siblings called `me*`).
        let trimmed = requested.trim_end_matches('/');
        let trimmed = if trimmed.is_empty() { "/" } else { trimmed };
        let typed = Path::new(trimmed);
        if typed.is_dir() {
            return Ok(DirBrowse {
                path: trimmed.to_string(),
                prefix: None,
                is_directory: true,
                exists: true,
                entries: Self::list_directories(trimmed, false)?,
            });
        }
        // The incomplete name is the last component; the directory to look in is its parent (the
        // current directory when the operator is typing a relative path).
        let parent = typed
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let prefix = typed.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        if !parent.is_dir() {
            return Err(DatabaseError::NotADirectory(parent.to_path_buf()));
        }
        let wanted = prefix.as_str();
        // A dot-prefixed prefix is an explicit request for the hidden ones (`.co` → `.config`).
        let entries = Self::list_directories(&parent.to_string_lossy(), wanted.starts_with('.'))?
            .into_iter()
            .filter(|entry| entry.name.starts_with(wanted))
            .collect();
        Ok(DirBrowse {
            path: parent.to_string_lossy().into_owned(),
            prefix: Some(prefix),
            is_directory: false,
            exists: typed.exists(),
            entries,
        })
    }

    // --- Per-model settings (`models-settings.yml`) -------------------------

    /// The path of the model-settings file: `database-dir/models-settings.yml`.
    ///
    /// Unlike workspaces and sessions it is a single document for the whole
    /// database, because the settings are a property of a model route, not of a
    /// workspace or a conversation.
    pub fn model_settings_file(&self) -> PathBuf {
        self.root.join(MODEL_SETTINGS_FILE)
    }

    /// Load the saved model settings. A missing file is an empty document (the
    /// feature is opt-in), never an error.
    pub fn load_model_settings(&self) -> Result<ModelSettings, DatabaseError> {
        let path = self.model_settings_file();
        if !path.exists() {
            return Ok(ModelSettings::default());
        }
        self.read_yaml(&path)
    }

    /// Persist the whole model-settings document (atomic write).
    pub fn save_model_settings(&self, settings: &ModelSettings) -> Result<(), DatabaseError> {
        self.write_yaml(&self.model_settings_file(), settings)
    }

    /// Insert or replace one provider by id, preserving insertion order, and return the
    /// resulting document.
    pub fn upsert_provider(&self, provider: Provider) -> Result<ModelSettings, DatabaseError> {
        let mut settings = self.load_model_settings()?;
        match settings.providers.iter_mut().find(|p| p.id == provider.id) {
            Some(existing) => *existing = provider,
            None => settings.providers.push(provider),
        }
        self.save_model_settings(&settings)?;
        Ok(settings)
    }

    /// Remove a provider **and the model settings that named it**, returning the resulting
    /// document.
    ///
    /// Dropping only the declaration would leave entries pointing at a provider that no longer
    /// exists: models no session could ever run, still listed in the settings modal.
    pub fn remove_provider(&self, id: &str) -> Result<ModelSettings, DatabaseError> {
        let mut settings = self.load_model_settings()?;
        settings.providers.retain(|p| p.id != id);
        settings.models.retain(|m| m.provider != id);
        self.save_model_settings(&settings)?;
        Ok(settings)
    }

    /// The declared providers, in order.
    pub fn providers(&self) -> Vec<Provider> {
        self.load_model_settings().map(|settings| settings.providers).unwrap_or_default()
    }

    /// The provider with `id`, if it is declared.
    pub fn provider(&self, id: &str) -> Option<Provider> {
        self.load_model_settings().ok()?.provider(id).cloned()
    }

    /// Insert or replace one model's settings by (`provider`, `id`), preserving insertion order,
    /// and return the resulting document.
    pub fn upsert_model_setting(&self, setting: ModelSetting) -> Result<ModelSettings, DatabaseError> {
        let mut settings = self.load_model_settings()?;
        match settings.models.iter_mut().find(|m| m.provider == setting.provider && m.id == setting.id) {
            Some(existing) => *existing = setting,
            None => settings.models.push(setting),
        }
        self.save_model_settings(&settings)?;
        Ok(settings)
    }

    /// Remove a model's settings by (`provider`, `id`) and return the resulting document.
    pub fn remove_model_setting(&self, provider: &str, id: &str) -> Result<ModelSettings, DatabaseError> {
        let mut settings = self.load_model_settings()?;
        settings.models.retain(|m| !(m.provider == provider && m.id == id));
        self.save_model_settings(&settings)?;
        Ok(settings)
    }

    /// The saved context window for (`provider`, `model`), if the operator configured one.
    pub fn model_context_length(&self, provider: &str, model: &str) -> Option<u64> {
        self.load_model_settings().ok()?.context_length(provider, model)
    }

    /// The saved vision capability for (`provider`, `model`), if the operator configured one.
    pub fn model_vision(&self, provider: &str, model: &str) -> Option<bool> {
        self.load_model_settings().ok()?.vision(provider, model)
    }

    // --- Path restrictions (`path-restrictions.yml`) ------------------------

    /// The path of the restrictions file: `database-dir/path-restrictions.yml`. Like the
    /// model settings it is one document for the whole deployment, because the agent's
    /// sandbox policy is a property of the deployment, not of a workspace.
    pub fn path_restrictions_file(&self) -> PathBuf {
        self.root.join(PATH_RESTRICTIONS_FILE)
    }

    /// Load the saved path restrictions. A missing file is an empty document (the
    /// default policy: read outside, write only the workspace), never an error.
    pub fn load_path_restrictions(&self) -> Result<PathRestrictions, DatabaseError> {
        let path = self.path_restrictions_file();
        if !path.exists() {
            return Ok(PathRestrictions::default());
        }
        self.read_yaml(&path)
    }

    /// Persist the whole path-restrictions document (atomic write).
    pub fn save_path_restrictions(&self, restrictions: &PathRestrictions) -> Result<(), DatabaseError> {
        self.write_yaml(&self.path_restrictions_file(), restrictions)
    }

    /// The file that holds the operator's custom system prompt.
    pub fn system_prompt_file(&self) -> PathBuf {
        self.root.join(SYSTEM_PROMPT_FILE)
    }

    /// Load the operator's custom system prompt, if one was saved.
    ///
    /// A missing file, an unreadable document, or a blank prompt all mean "no custom
    /// prompt": the caller falls back to the built-in default rather than sending an empty
    /// system message.
    pub fn load_system_prompt(&self) -> Result<Option<String>, DatabaseError> {
        let path = self.system_prompt_file();
        if !path.exists() {
            return Ok(None);
        }
        let setting: SystemPromptSetting = self.read_yaml(&path)?;
        Ok(setting.prompt.map(|prompt| prompt.trim().to_string()).filter(|prompt| !prompt.is_empty()))
    }

    /// Save (or clear) the operator's custom system prompt.
    ///
    /// `None` removes the file, so "the operator reset it" is the same state as "never
    /// set" — the built-in default applies again.
    pub fn save_system_prompt(&self, prompt: Option<&str>) -> Result<(), DatabaseError> {
        let path = self.system_prompt_file();
        match prompt.map(str::trim).filter(|prompt| !prompt.is_empty()) {
            Some(prompt) => self.write_yaml(&path, &SystemPromptSetting { prompt: Some(prompt.to_string()) }),
            None => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.into()),
            },
        }
    }

    /// The file that holds the audio-transcriber settings.
    pub fn transcriber_settings_file(&self) -> PathBuf {
        self.root.join(TRANSCRIBER_SETTINGS_FILE)
    }

    /// Load the audio-transcriber settings.
    ///
    /// A missing file means the defaults: transcription is on, pointing at the local
    /// whisper.cpp server (`http://127.0.0.1:1929`).
    pub fn load_transcriber_settings(&self) -> Result<TranscriberSettings, DatabaseError> {
        let path = self.transcriber_settings_file();
        if !path.exists() {
            return Ok(TranscriberSettings::default());
        }
        self.read_yaml(&path)
    }

    /// Persist the audio-transcriber settings (atomic write).
    pub fn save_transcriber_settings(&self, settings: &TranscriberSettings) -> Result<(), DatabaseError> {
        self.write_yaml(&self.transcriber_settings_file(), settings)
    }

    // --- Skills (`skills/`, `pending-skills/`, `skills-settings.yml`) ---------

    /// `<database root>/skills`.
    pub fn skills_dir(&self) -> PathBuf {
        self.root.join(SKILLS_DIR)
    }

    /// `<database root>/pending-skills`.
    pub fn pending_skills_dir(&self) -> PathBuf {
        self.root.join(PENDING_SKILLS_DIR)
    }

    /// `<database root>/skills-settings.yml`.
    pub fn skills_settings_file(&self) -> PathBuf {
        self.root.join(SKILLS_SETTINGS_FILE)
    }

    /// Load the enablement of the skill library. A missing file is the empty setting
    /// (skills are opt-in: nothing is enabled until the operator says so).
    pub fn load_skills_settings(&self) -> Result<SkillsSettings, DatabaseError> {
        let path = self.skills_settings_file();
        if !path.exists() {
            return Ok(SkillsSettings::default());
        }
        self.read_yaml(&path)
    }

    /// Persist the whole setting (atomic write).
    pub fn save_skills_settings(&self, settings: &SkillsSettings) -> Result<(), DatabaseError> {
        self.write_yaml(&self.skills_settings_file(), settings)
    }

    /// The skills enabled for every session.
    pub fn enabled_skills(&self) -> BTreeSet<String> {
        self.load_skills_settings().map(|settings| settings.enabled).unwrap_or_default()
    }

    /// Turn one skill on or off for every session, persisting the setting.
    pub fn set_skill_enabled(&self, name: &str, enabled: bool) -> Result<(), DatabaseError> {
        let mut settings = self.load_skills_settings()?;
        if enabled {
            settings.enabled.insert(name.to_string());
        } else {
            settings.enabled.remove(name);
        }
        self.save_skills_settings(&settings)
    }

    // --- MCP servers (`mcp-servers.yml`) --------------------------------------

    /// `<database root>/mcp-servers.yml`.
    pub fn mcp_servers_file(&self) -> PathBuf {
        self.root.join(MCP_SERVERS_FILE)
    }

    /// Load the MCP server declarations. A missing file is "none declared".
    pub fn load_mcp_servers(&self) -> Result<McpServers, DatabaseError> {
        let path = self.mcp_servers_file();
        if !path.exists() {
            return Ok(McpServers::default());
        }
        self.read_yaml(&path)
    }

    /// Persist the whole declaration (atomic write).
    pub fn save_mcp_servers(&self, servers: &McpServers) -> Result<(), DatabaseError> {
        self.write_yaml(&self.mcp_servers_file(), servers)
    }

    /// Insert or replace one server declaration, keyed by `id` (its position is kept).
    pub fn upsert_mcp_server(&self, config: &McpServerConfig) -> Result<McpServers, DatabaseError> {
        let mut all = self.load_mcp_servers()?;
        match all.servers.iter_mut().find(|server| server.id == config.id) {
            Some(existing) => *existing = config.clone(),
            None => all.servers.push(config.clone()),
        }
        self.save_mcp_servers(&all)?;
        Ok(all)
    }

    /// Forget one server declaration. Removing something that is not there is fine.
    pub fn remove_mcp_server(&self, id: &str) -> Result<McpServers, DatabaseError> {
        let mut all = self.load_mcp_servers()?;
        all.servers.retain(|server| server.id != id);
        self.save_mcp_servers(&all)?;
        Ok(all)
    }

    /// `<database root>/mcp-attachments`.
    pub fn mcp_attachments_dir(&self) -> PathBuf {
        self.root.join(MCP_ATTACHMENTS_DIR)
    }

    /// Store one bridged attachment (an image an MCP tool returned) and return its path.
    ///
    /// Attachments are content-addressed inside a per-session directory, so the same image
    /// returned twice is stored once, and a session's files are recognizable on disk. An empty
    /// session id (a caller with no session) lands in `shared/`.
    pub fn write_mcp_attachment(&self, session: &str, bytes: &[u8], extension: &str) -> Result<PathBuf, DatabaseError> {
        self.write_content_addressed(&self.mcp_attachments_dir(), session, bytes, extension)
    }

    /// `<database root>/attachments` — uploaded images, one directory per session.
    /// The session's **runtime** directory: the private `/tmp` and `/dev/shm` a session's
    /// commands bind while its virtual screen is up.
    ///
    /// It is deliberately **not** created here: the desktop pair creates it when it starts
    /// and removes it when it stops, so a session's temporary area exists exactly as long as
    /// its screen does (`specs/new-feature-fs-redirection.md` §6). A session that never opens
    /// a screen never has one, and its commands see the host's `/tmp` as before.
    /// `<database root>/runtime` — the tree every session's runtime directory lives under.
    ///
    /// It is cleared once at start-up (nothing in a fresh process owns anything in it) and a
    /// session's own directory is removed with its screen, so the tree cannot grow one directory per
    /// session that ever opened one.
    pub fn runtime_root(&self) -> PathBuf {
        self.root.join("runtime")
    }

    pub fn session_runtime_dir(&self, session: &str) -> PathBuf {
        // The id is a uuid in practice, but this is still a caller-supplied string on its way
        // to a path: anything that is not a plain name character becomes `_`, so no input can
        // climb out of the runtime root.
        let segment: String = session
            .trim()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        self.root.join("runtime").join(if segment.is_empty() { "shared".to_string() } else { segment })
    }

    pub fn attachments_dir(&self) -> PathBuf {
        self.root.join(ATTACHMENTS_DIR)
    }

    /// Store one **uploaded** image attachment and return its path.
    ///
    /// Same contract as [`Database::write_mcp_attachment`] — content-addressed, per-session, with
    /// an empty session id landing in `shared/` — under [`ATTACHMENTS_DIR`]. Content addressing is
    /// also what makes the store idempotent: attaching the same picture twice writes one file.
    pub fn write_attachment(&self, session: &str, bytes: &[u8], extension: &str) -> Result<PathBuf, DatabaseError> {
        self.write_content_addressed(&self.attachments_dir(), session, bytes, extension)
    }

    /// Resolve one stored **uploaded** attachment by file name, for serving it to the browser.
    ///
    /// `name` must be a plain file name: this is the one place a request-supplied string becomes a
    /// path, so anything with a separator, a parent component, a root, or a leading dot is refused
    /// rather than resolved. `None` also covers "the session has no such attachment", so a caller
    /// cannot use the difference to probe the filesystem.
    pub fn attachment_path(&self, session: &str, name: &str) -> Option<PathBuf> {
        use std::path::Component;
        let trimmed = session.trim();
        if trimmed.is_empty() || trimmed.contains(['/', '\\']) || trimmed.starts_with('.') {
            return None;
        }
        let mut components = Path::new(name).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(file)), None) => {
                let name = file.to_str()?;
                if name.starts_with('.') {
                    return None;
                }
                let path = self.attachments_dir().join(trimmed).join(name);
                path.is_file().then_some(path)
            }
            _ => None,
        }
    }

    /// Write `bytes` into `dir/<scope>/<sha1>.<extension>`, reusing the file when it is already
    /// there (the shared body of both attachment stores).
    fn write_content_addressed(&self, dir: &Path, session: &str, bytes: &[u8], extension: &str) -> Result<PathBuf, DatabaseError> {
        let trimmed = session.trim();
        let scope = if trimmed.is_empty() { "shared" } else { trimmed };
        let mut hasher = Sha1::new();
        hasher.update(bytes);
        let digest = format!("{:x}", hasher.finalize());
        let extension = extension.trim().trim_start_matches('.');
        let extension = if extension.is_empty() { "bin" } else { extension };
        let path = dir.join(scope).join(format!("{digest}.{extension}"));
        if !path.exists() {
            self.write_bytes(&path, bytes)?;
        }
        Ok(path)
    }

    /// Every skill document on disk, in name order.
    ///
    /// Discovery is by **layout**, not by a manifest: a directory under `skills/` holding a
    /// `SKILL.md` is a bundle, a `<name>.md` directly under it is a flat skill, and
    /// anything else (a stray note, a dotfile) is ignored — so an author can keep working
    /// files beside a skill without them being catalogued.
    pub fn skill_documents(&self) -> Vec<SkillDocument> {
        let Ok(read) = fs::read_dir(self.skills_dir()) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in read.flatten() {
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if file_name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                let document = path.join(SKILL_DOCUMENT);
                if document.is_file() {
                    found.push(SkillDocument { name: file_name.to_string(), path: document, bundle: true });
                }
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
                let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or(file_name).to_string();
                found.push(SkillDocument { name: stem, path, bundle: false });
            }
        }
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found
    }

    /// One skill document's text.
    pub fn read_skill_document(&self, document: &SkillDocument) -> Result<String, DatabaseError> {
        Ok(fs::read_to_string(&document.path)?)
    }

    /// Write a skill as a directory bundle (`skills/<name>/SKILL.md`), atomically.
    pub fn write_skill_document(&self, name: &str, text: &str) -> Result<(), DatabaseError> {
        let dir = self.skills_dir().join(name);
        fs::create_dir_all(&dir)?;
        self.write_text(&dir.join(SKILL_DOCUMENT), text)
    }

    /// Remove a skill's bundle and, when present, a flat document of the same name.
    pub fn remove_skill_document(&self, name: &str) -> Result<(), DatabaseError> {
        let bundle = self.skills_dir().join(name);
        if bundle.is_dir() {
            fs::remove_dir_all(&bundle)?;
        }
        let flat = self.skills_dir().join(format!("{name}.md"));
        if flat.is_file() {
            fs::remove_file(&flat)?;
        }
        Ok(())
    }

    /// Stage an agent's proposal as `<pending-skills>/<name>.yml`.
    pub fn save_pending_skill(&self, proposal: &PendingSkill) -> Result<(), DatabaseError> {
        let dir = self.pending_skills_dir();
        fs::create_dir_all(&dir)?;
        self.write_yaml(&dir.join(format!("{}.yml", proposal.name)), proposal)
    }

    /// The staged proposals, newest first (a malformed proposal is skipped rather than
    /// failing the whole queue).
    pub fn list_pending_skills(&self) -> Vec<PendingSkill> {
        let Ok(read) = fs::read_dir(self.pending_skills_dir()) else {
            return Vec::new();
        };
        let mut found: Vec<(SystemTime, PendingSkill)> = Vec::new();
        for entry in read.flatten() {
            let path = entry.path();
            if !matches!(path.extension().and_then(|ext| ext.to_str()), Some("yml") | Some("yaml")) {
                continue;
            }
            let Ok(proposal) = self.read_yaml::<PendingSkill>(&path) else {
                continue;
            };
            let modified = entry.metadata().and_then(|meta| meta.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            found.push((modified, proposal));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found.into_iter().map(|(_, proposal)| proposal).collect()
    }

    /// Discard a staged proposal (a missing one is not an error).
    pub fn remove_pending_skill(&self, name: &str) -> Result<(), DatabaseError> {
        for extension in ["yml", "yaml", "json"] {
            let path = self.pending_skills_dir().join(format!("{name}.{extension}"));
            if path.exists() {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    // --- Internal (de)serialization ----------------------------------------

    fn read_yaml<T: serde::de::DeserializeOwned>(&self, path: &Path) -> Result<T, DatabaseError> {
        let data = fs::read_to_string(path)?;
        Ok(serde_yaml::from_str(&data)?)
    }

    /// Write a text document atomically (stage a `.tmp` beside it, then rename).
    fn write_text(&self, path: &Path, text: &str) -> Result<(), DatabaseError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("md.tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn write_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), DatabaseError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("bin.tmp");
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn write_yaml<T: Serialize>(&self, path: &Path, value: &T) -> Result<(), DatabaseError> {
        let yaml = serde_yaml::to_string(value)?;
        // Write atomically-ish: write to a temp file then rename, so a crash
        // mid-write never leaves a half-written session behind.
        let tmp = path.with_extension("yaml.tmp");
        fs::write(&tmp, &yaml)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Normalize a filesystem path to an absolute form with no `.` or `..`
/// components, matching the workspace spec (`path` must be normalized).
///
/// Returns the string form. A path that cannot be made absolute falls back to
/// its original (absolute) string.
fn normalize_path(path: &str) -> String {
    let p = Path::new(path);
    let abs: PathBuf = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(p)).unwrap_or_else(|_| p.to_path_buf())
    };

    // Collapse `.` / `..` by walking components, without resolving symlinks.
    let mut out: Vec<std::path::Component> = Vec::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.last().is_some_and(|c| !matches!(c, std::path::Component::RootDir)) {
                    out.push(comp);
                } else {
                    out.pop();
                }
            }
            other => out.push(other),
        }
    }
    let rebuilt = PathBuf::from(out.iter().map(|c| c.as_os_str()).collect::<PathBuf>());
    rebuilt.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_written_before_containers_existed_reads_as_off_with_nothing_allowed() {
        // The two fields are additive, and that is the property an upgrade depends on: a workspace file
        // written before the container feature existed must read as "no containers, no images allowed"
        // rather than failing to load or defaulting to something permissive.
        let mut workspace = a_workspace_record();
        workspace.containers = true;
        workspace.allowed_images = vec![
            AllowedImage { rule: "sha256:abc".to_string(), digest: Some("sha256:abc".to_string()) },
            AllowedImage { rule: "alpine:3.20".to_string(), digest: Some("sha256:def".to_string()) },
            AllowedImage { rule: "ghcr.io/owner/app/*".to_string(), digest: None },
        ];
        let text = serde_yaml::to_string(&workspace).expect("the document");
        assert!(text.contains("containers: true"), "{text}");
        assert!(text.contains("alpine:3.20"), "{text}");
        let back: Workspace = serde_yaml::from_str(&text).expect("the document reads");
        assert_eq!(back.containers, workspace.containers);
        assert_eq!(back.allowed_images, workspace.allowed_images);
        // A digest rule carries the digest it names; a wildcard carries none (it is resolved live).
        assert_eq!(back.allowed_images[2].digest, None);

        // And the same document with the two keys removed — exactly what a file from before the feature
        // looks like — reads as off with an empty list. Removed through the parsed document rather than
        // by filtering lines: `allowed_images` is a YAML sequence, and dropping its `- rule:` lines
        // leaves the `digest:` lines behind, which is how the first version of this test corrupted the
        // document instead of ageing it.
        let mut value: serde_yaml::Value = serde_yaml::from_str(&text).expect("the document");
        if let serde_yaml::Value::Mapping(mapping) = &mut value {
            mapping.remove(serde_yaml::Value::String("containers".to_string()));
            mapping.remove(serde_yaml::Value::String("allowed_images".to_string()));
        }
        let older: Workspace =
            serde_yaml::from_str(&serde_yaml::to_string(&value).expect("yaml")).expect("an older document reads");
        assert!(!older.containers, "no containers unless an operator says so");
        assert!(older.allowed_images.is_empty(), "and nothing allowed until they list it");
    }

    fn a_workspace_record() -> Workspace {
        Workspace {
            id: "ws-1".to_string(),
            name: "work".to_string(),
            visibility: default_visibility(),
            created: today(),
            desktop: false,
            desktop_geometry: None,
            gpu: false,
            vm: false,
            containers: false,
            allowed_images: Vec::new(),
            image_admin: false,
            full_access: full_access_disabled(),
            env: Vec::new(),
            path: "/work".to_string(),
        }
    }

    /// Full access is off unless an operator turns it on, and while it is on it **supersedes** every
    /// switch that exists because of the sandbox — without erasing any of them
    /// (`specs/full-access-specs.md` §1.1, §1.3).
    #[test]
    fn full_access_is_disabled_by_default_and_supersedes_the_sandbox_switches() {
        assert_eq!(FULL_ACCESS_DISABLED, "disabled");
        assert_eq!(FULL_ACCESS_ENABLED, "enabled");
        // The two words, the booleans a caller may send, and a typo refused by name — a value that
        // silently changed the sandbox would be the one unthinkable bug of this feature.
        assert_eq!(parse_full_access("enabled").unwrap(), FULL_ACCESS_ENABLED);
        assert_eq!(parse_full_access("  ENABLED ").unwrap(), FULL_ACCESS_ENABLED);
        assert_eq!(parse_full_access("true").unwrap(), FULL_ACCESS_ENABLED);
        assert_eq!(parse_full_access("false").unwrap(), FULL_ACCESS_DISABLED);
        assert!(parse_full_access("yes").expect_err("a typo is refused").contains("not a full-access value"));

        // A new workspace is sandboxed.
        let workspace = a_workspace_record();
        assert_eq!(workspace.full_access, FULL_ACCESS_DISABLED, "a new workspace is sandboxed");
        assert!(!workspace.full_access_enabled());

        // A file written before the field existed reads as disabled (and one that is unreadable does
        // too: the fail-closed direction).
        let older: Workspace = serde_yaml::from_str(
            "id: ws-1\nname: work\nvisibility: listing\ncreated: today\npath: /work\n",
        )
        .expect("a record without the field");
        assert_eq!(older.full_access, FULL_ACCESS_DISABLED);
        let odd = Workspace { full_access: "ENABLED".to_string(), ..a_workspace_record() };
        assert!(odd.full_access_enabled(), "the word is matched case-insensitively");
        let garbage = Workspace { full_access: "maybe".to_string(), ..a_workspace_record() };
        assert!(!garbage.full_access_enabled(), "anything else is sandboxed: fail closed");

        // Every sandbox-born switch on: sandboxed, they are what they say…
        let mut all_on = Workspace {
            desktop: true,
            gpu: true,
            vm: true,
            containers: true,
            image_admin: true,
            ..a_workspace_record()
        };
        assert!(all_on.desktop_enabled() && all_on.gpu_enabled() && all_on.vm_enabled());
        assert!(all_on.containers_enabled() && all_on.image_admin_enabled());

        // …and with full access they are all superseded, while the stored values stay as they were:
        // turning full access off must give the operator back the configuration they had.
        all_on.full_access = FULL_ACCESS_ENABLED.to_string();
        assert!(!all_on.desktop_enabled(), "no screen in a full-access workspace");
        assert!(!all_on.gpu_enabled(), "the host's /dev is simply there");
        assert!(!all_on.vm_enabled(), "no machines");
        assert!(!all_on.containers_enabled(), "no containers");
        assert!(!all_on.image_admin_enabled(), "and no store access");
        assert!(
            all_on.desktop && all_on.gpu && all_on.vm && all_on.containers && all_on.image_admin,
            "the stored switches are untouched",
        );
    }

    /// The environment a workspace hands its commands: the small language of a value, and the names it
    /// may not take.
    #[test]
    fn a_workspace_variable_expands_the_harness_environment_and_escapes_the_dollar() {
        let harness = |name: &str| match name {
            "HOST" => Some("registry.internal".to_string()),
            "PORT" => Some("5000".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        // The three shapes the operator asked for: a bare variable, one rendered inside a URL, and the
        // escape that leaves a literal `${` for something else to expand.
        assert_eq!(interpolate("${HOST}", harness), "registry.internal");
        assert_eq!(interpolate("http://${HOST}/test", harness), "http://registry.internal/test");
        assert_eq!(interpolate("${HOST}:${PORT}", harness), "registry.internal:5000");
        assert_eq!(interpolate("$${HOST}", harness), "${HOST}");
        assert_eq!(interpolate("a $${HOST} b", harness), "a ${HOST} b");
        // A variable the harness does not have expands to nothing rather than failing a command over a
        // name somebody forgot to export, and a set-but-empty one is empty.
        assert_eq!(interpolate("[${MISSING}]", harness), "[]");
        assert_eq!(interpolate("[${EMPTY}]", harness), "[]");
        // Everything else is literal: a lone `$`, a brace with no name, a `${` with no closing brace,
        // and a name that is not an identifier.
        assert_eq!(interpolate("100$ and ${ not a name }", harness), "100$ and ${ not a name }");
        assert_eq!(interpolate("${UNCLOSED", harness), "${UNCLOSED");
        assert_eq!(interpolate("${2FA}", harness), "${2FA}");
        // A name that repeats is expanded every time, and the scan never re-reads what it emitted.
        assert_eq!(interpolate("${HOST}${HOST}", harness), "registry.internalregistry.internal");
    }

    #[test]
    fn a_workspace_cannot_take_the_harnesss_own_variables_or_set_one_twice() {
        let variable = |name: &str, value: &str| EnvVar { name: name.to_string(), value: value.to_string() };
        assert!(validate_env(&[variable("HTTP_PROXY", "http://proxy:3128")]).is_ok());
        assert!(validate_env(&[variable("_private", "1")]).is_ok());
        // An identifier: no leading digit, no dash, no `=`, no empty name.
        for bad in ["2FA", "MY-VAR", "MY VAR", "", "MY=VAR"] {
            assert!(validate_env(&[variable(bad, "x")]).is_err(), "{bad} is not a variable name");
        }
        // The harness's own namespace and the display's.
        for reserved in ["SYSTEM_SESSION_ID", "SYSTEM_HOME", "DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY"] {
            let refused = validate_env(&[variable(reserved, "x")]).expect_err("must be refused");
            assert!(refused.contains("the harness's own"), "{refused}");
        }
        // One value per variable.
        let twice = validate_env(&[variable("PATH", "/a"), variable("PATH", "/b")]).expect_err("must be refused");
        assert!(twice.contains("set twice"), "{twice}");
    }


    fn temp_db(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("harness-db-{tag}-{}", std::process::id()))
    }

    #[test]
    fn a_new_workspace_has_no_desktop_and_an_old_file_keeps_one() {
        let db = Database::new(temp_db("workspace-desktop")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());

        // New: off by default, because most workspaces do not need a screen.
        let workspace = db.create_workspace("plain", "/tmp/plain").unwrap();
        assert!(!workspace.desktop, "a new workspace starts without a desktop");
        assert!(!db.get_workspace(&workspace.id).unwrap().desktop);

        // The operator turns it on (or off) through the dialog's single write.
        let configured = db.configure_workspace(&workspace.id, None, Some(true), None, None, None, None, None, None, None, None).unwrap();
        assert!(configured.desktop);
        assert_eq!(configured.name, "plain", "a field the caller omits is left alone");
        assert!(db.get_workspace(&workspace.id).unwrap().desktop);

        // Renaming does not disturb it.
        db.rename_workspace(&workspace.id, "renamed").unwrap();
        let renamed = db.get_workspace(&workspace.id).unwrap();
        assert_eq!(renamed.name, "renamed");
        assert!(renamed.desktop, "the rename keeps the desktop it had");

        // A file written before the field existed has no `desktop` key: it must keep its desktop,
        // because an upgrade may not take one away.
        let file = db.workspace_file(&workspace.id);
        let text = std::fs::read_to_string(&file).unwrap();
        let without = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("desktop:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&file, format!("{without}\n")).unwrap();
        assert!(
            db.get_workspace(&workspace.id).unwrap().desktop,
            "a workspace file without the field is enabled"
        );

        // The desktop's **resolution** is a workspace setting too, and it follows the same rule: a new
        // workspace names none (the deployment default), and the settings dialog's write is one field
        // among the others.
        assert_eq!(workspace.desktop_geometry, None, "a new workspace names no resolution");
        let configured = db
            .configure_workspace(&workspace.id, None, None, Some("1920x1080"), None, None, None, None, None, None, None)
            .unwrap();
        assert_eq!(configured.desktop_geometry.as_deref(), Some("1920x1080"));
        assert_eq!(
            db.get_workspace(&workspace.id).unwrap().desktop_geometry.as_deref(),
            Some("1920x1080"),
            "and it survives the file",
        );
        // A rename leaves it alone, exactly as it leaves the switch alone.
        db.rename_workspace(&workspace.id, "renamed again").unwrap();
        assert_eq!(
            db.get_workspace(&workspace.id).unwrap().desktop_geometry.as_deref(),
            Some("1920x1080"),
            "the rename keeps the resolution it had",
        );
        // A file written before the field existed has no key, which *is* the default: nothing is
        // lost on upgrade, and the screen is the size it always was.
        let text = std::fs::read_to_string(&file).unwrap();
        let without = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("desktop_geometry:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&file, format!("{without}\n")).unwrap();
        assert_eq!(
            db.get_workspace(&workspace.id).unwrap().desktop_geometry,
            None,
            "a workspace file without the field names no resolution (the deployment default)",
        );

        // The GPU switch is the third workspace attribute, and it follows the *opposite* rule from
        // `desktop`: absent means **off**, because the sandbox never had a GPU node to preserve.
        assert!(!workspace.gpu, "a new workspace has no GPU access");
        let configured = db.configure_workspace(&workspace.id, None, None, None, Some(true), None, None, None, None, None, None).unwrap();
        assert!(configured.gpu);
        assert_eq!(
            db.get_workspace(&workspace.id).unwrap().gpu,
            true,
            "and it survives the file",
        );
        db.rename_workspace(&workspace.id, "renamed once more").unwrap();
        assert!(db.get_workspace(&workspace.id).unwrap().gpu, "the rename keeps it");
        let text = std::fs::read_to_string(&file).unwrap();
        let without = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("gpu:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&file, format!("{without}\n")).unwrap();
        assert!(
            !db.get_workspace(&workspace.id).unwrap().gpu,
            "a workspace file without the field has no GPU access",
        );

        // The VM switch is the fourth, and it follows the GPU rule: absent means off, because no
        // workspace has ever had a machine to preserve (`specs/qemu-vms-specs.md`).
        assert!(!db.get_workspace(&workspace.id).unwrap().vm, "a new workspace has no VMs");
        let configured = db.configure_workspace(&workspace.id, None, None, None, None, Some(true), None, None, None, None, None).unwrap();
        assert!(configured.vm);
        assert_eq!(db.get_workspace(&workspace.id).unwrap().vm, true, "and it survives the file");
        db.rename_workspace(&workspace.id, "renamed for the VMs too").unwrap();
        assert!(db.get_workspace(&workspace.id).unwrap().vm, "the rename keeps it");
        let text = std::fs::read_to_string(&file).unwrap();
        let without = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("vm:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&file, format!("{without}\n")).unwrap();
        assert!(
            !db.get_workspace(&workspace.id).unwrap().vm,
            "a workspace file without the field has no VMs",
        );
        let _ = std::fs::remove_dir_all(db.root());
    }

    #[test]
    fn a_relative_database_root_is_opened_absolute() {
        // Reported live: the harness started with `--database-dir temp/harness-db`, and every
        // command in a session whose screen was up failed with `refusing to run 'bash': the session
        // directory temp/harness-db/runtime/<id>/tmp does not exist` (exit 125). The directory *did*
        // exist — relative to the harness's working directory — while the sandbox wrapper resolves
        // everything it is handed from the **workspace** it runs the command in. A database root is
        // now made absolute on the way in, exactly as a workspace path already was, so nothing
        // derived from it can mean two different places.
        let cwd = std::env::current_dir().expect("a working directory");
        let repo_temp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../temp");
        // Relative on purpose, and still inside the project-local `temp/` whatever the test's
        // working directory is (the crate's own, or the workspace root).
        let relative = repo_temp
            .strip_prefix(&cwd)
            .expect("the crate lives inside the repository")
            .join(format!("harness-db-relative-{}", std::process::id()));
        assert!(relative.is_relative(), "the fixture must be a relative path: {relative:?}");

        let db = Database::new(&relative).expect("a relative root opens");
        assert!(db.root().is_absolute(), "the root is absolute: {:?}", db.root());
        assert!(
            db.root().ends_with(format!("harness-db-relative-{}", std::process::id())),
            "…and it is the directory that was asked for, with every `..` resolved: {:?} vs {relative:?}",
            db.root()
        );
        let runtime = db.session_runtime_dir("session-1");
        assert!(runtime.is_absolute(), "everything derived from it is absolute: {runtime:?}");
        assert!(runtime.starts_with(db.root()), "{runtime:?} is inside {:?}", db.root());
        let _ = std::fs::remove_dir_all(db.root());
    }

    #[test]
    fn uploaded_attachments_are_content_addressed_per_session() {
        let db = Database::new(temp_db("attachments")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());

        let first = db.write_attachment("session-1", b"the same picture", "png").unwrap();
        let again = db.write_attachment("session-1", b"the same picture", "png").unwrap();
        assert_eq!(first, again, "the same bytes are stored once");
        assert_eq!(std::fs::read(&first).unwrap(), b"the same picture");
        // …under the upload directory, scoped to the session, with the extension it was given.
        assert!(first.starts_with(db.attachments_dir()));
        assert_eq!(first.parent().unwrap().file_name().unwrap(), "session-1");
        assert_eq!(first.extension().unwrap(), "png");

        // A different session gets its own copy (a session's files are recognizable on disk), and
        // a caller with no session lands in `shared/`.
        let other = db.write_attachment("session-2", b"the same picture", "png").unwrap();
        assert_ne!(first, other);
        let shared = db.write_attachment("", b"the same picture", "png").unwrap();
        assert_eq!(shared.parent().unwrap().file_name().unwrap(), "shared");
        // A blank extension still yields a file.
        assert_eq!(db.write_attachment("session-1", b"blob", "").unwrap().extension().unwrap(), "bin");
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn serving_an_attachment_refuses_anything_but_a_plain_file_name() {
        // The one place a request-supplied string becomes a path: a traversal attempt must not
        // resolve, and an unknown name must be indistinguishable from a refused one.
        let db = Database::new(temp_db("attachment-serve")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let stored = db.write_attachment("session-1", b"image bytes", "jpg").unwrap();
        let name = stored.file_name().unwrap().to_string_lossy().to_string();

        // The session runtime dir is derived, never created: the desktop pair owns its
        // lifetime, and a hostile id cannot climb out of the runtime root.
        let runtime = db.session_runtime_dir("session-1");
        assert!(runtime.ends_with("runtime/session-1"), "{runtime:?}");
        assert!(!runtime.exists(), "nothing is created by naming it");
        assert!(db.session_runtime_dir("../../etc").starts_with(db.root().join("runtime")), "no climbing out");
        assert_eq!(db.attachment_path("session-1", &name), Some(stored.clone()));
        for hostile in [
            "../../etc/passwd",
            "../session-2/x.jpg",
            "nested/x.jpg",
            "/etc/passwd",
            ".hidden",
            "",
            "..",
        ] {
            assert_eq!(db.attachment_path("session-1", hostile), None, "{hostile} must not resolve");
        }
        // Unknown file, unknown session, and a session id that tries to escape its directory.
        assert_eq!(db.attachment_path("session-1", "0000.jpg"), None);
        assert_eq!(db.attachment_path("session-9", &name), None);
        assert_eq!(db.attachment_path("..", &name), None);
        assert_eq!(db.attachment_path("", &name), None);
        assert_eq!(db.attachment_path("a/b", &name), None);
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn create_and_list_workspaces_newest_first() {
        let db = Database::new(temp_db("list")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());

        let w1 = db.create_workspace("alpha", "/work/alpha").unwrap();
        let w2 = db.create_workspace("bravo", "/work/bravo").unwrap();

        let list = db.list_workspaces().unwrap();
        assert_eq!(list.len(), 2);
        // Both default to `listing` visibility.
        assert_eq!(w1.visibility, VISIBILITY_LISTING);
        assert_eq!(w2.name, "bravo");
        // Files are named `workspace_<id>.yaml` (string suffix check, not a
        // path component check).
        assert!(db.workspace_file(&w1.id).file_name().unwrap().to_string_lossy().starts_with("workspace_"));
        assert!(db.workspace_file(&w1.id).to_string_lossy().ends_with(".yaml"));

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn workspace_file_layout_matches_spec() {
        let db = Database::new(temp_db("layout")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();

        // database-dir/workspace_<uuid>.yaml
        assert!(db.workspace_file(&ws.id).starts_with(&db.root));
        // sessions go under database-dir/<wp_uuid>/
        assert!(db.session_file(&ws.id, "s1").starts_with(db.workspace_dir(&ws.id)));

        // Persist then reload the workspace file to confirm the on-disk shape.
        let yaml = fs::read_to_string(db.workspace_file(&ws.id)).unwrap();
        assert!(yaml.contains("id:"));
        assert!(yaml.contains(&ws.id));
        assert!(yaml.contains("name:"));
        assert!(yaml.contains(&ws.name));
        assert!(yaml.contains("visibility:"));
        assert!(yaml.contains("path:"));
        assert!(yaml.contains("/proj"));

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn path_is_normalized_without_dot_components() {
        let db = Database::new(temp_db("norm")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());

        let ws = db.create_workspace("rel", "../somewhere/./x").unwrap();
        // No `.` or `..` should remain in the stored path.
        assert!(!ws.path.contains("/./"));
        assert!(!ws.path.contains("/../"));
        assert!(Path::new(&ws.path).is_absolute());

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn create_save_and_list_sessions_sorted_newest_first() {
        let db = Database::new(temp_db("sessions")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();

        let mut s1 = db.create_session(&ws.id, "first").unwrap();
        let mut s2 = db.create_session(&ws.id, "second").unwrap();
        // Give them distinct content to survive round-trip.
        s1.messages.push(Message::user("hello"));
        s2.messages.push(Message::user("hello"));
        s2.messages.push(Message::assistant(Some("hi".to_string())));
        db.save_session(&s1).unwrap();
        db.save_session(&s2).unwrap();

        let list = db.list_sessions(&ws.id).unwrap();
        assert_eq!(list.len(), 2);
        // Both share today's date; the mtime tiebreak orders second (written last)
        // first, so ordering is stable.
        assert!(list.iter().all(|s| s.workspace == ws.id));

        // The session file records the messages.
        let yaml = fs::read_to_string(db.session_file(&ws.id, &s2.id)).unwrap();
        assert!(yaml.contains("workspace:"));
        assert!(yaml.contains(&s2.workspace));
        assert!(yaml.contains("id:"));
        assert!(yaml.contains("name:"));
        assert!(yaml.contains("messages:"));
        assert!(yaml.contains("role"));

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn session_persistence_round_trip() {
        let db = Database::new(temp_db("roundtrip")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();

        let mut s = db.create_session(&ws.id, "keep").unwrap();
        s.model = Some("gpt-4o".to_string());
        s.messages.push(Message::user("hey"));
        s.messages.push(Message::assistant(Some("yo".to_string())));
        db.save_session(&s).unwrap();

        let loaded = db.load_session(&s.id).unwrap().expect("session loaded");
        assert_eq!(loaded.id, s.id);
        assert_eq!(loaded.name, "keep");
        assert_eq!(loaded.model.as_deref(), Some("gpt-4o"));
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].role, "user");
        assert_eq!(loaded.messages[1].role, "assistant");

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn rename_and_archive_session() {
        let db = Database::new(temp_db("rename")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();
        let s = db.create_session(&ws.id, "old").unwrap();

        db.rename_session(&s.id, "new").unwrap();
        let renamed = db.load_session(&s.id).unwrap().unwrap();
        assert_eq!(renamed.name, "new");

        db.archive_session(&s.id).unwrap();
        let archived = db.load_session(&s.id).unwrap().unwrap();
        assert_eq!(archived.visibility, VISIBILITY_ARCHIVED);

        // Archived sessions are still loadable but hidden from the listing.
        let listed = db.list_sessions(&ws.id).unwrap();
        assert!(listed.iter().all(|s| s.visibility == VISIBILITY_LISTING));

        db.unarchive_session(&s.id).unwrap();
        let listed = db.list_sessions(&ws.id).unwrap();
        assert_eq!(listed.len(), 1);

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn fork_session_copies_messages_with_new_id() {
        let db = Database::new(temp_db("fork")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();
        let mut s = db.create_session(&ws.id, "orig").unwrap();
        s.messages.push(Message::user("base"));
        db.save_session(&s).unwrap();

        let fork = db.fork_session(&s.id, "copy").unwrap();
        assert_ne!(fork.id, s.id);
        assert_eq!(fork.workspace, ws.id);
        assert_eq!(fork.messages.len(), 1);
        assert_eq!(fork.messages[0].role, "user");

        // Both sessions now coexist under the same workspace.
        assert_eq!(db.list_sessions(&ws.id).unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn delete_session_removes_its_file_and_its_attachments() {
        let db = Database::new(temp_db("delete-session")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();
        let s = db.create_session(&ws.id, "s").unwrap();
        let other = db.create_session(&ws.id, "other").unwrap();
        // One uploaded image for each session, so a delete that removed the whole store would show.
        let mine = db.write_attachment(&s.id, b"\x89PNG mine", "png").unwrap();
        let theirs = db.write_attachment(&other.id, b"\x89PNG theirs", "png").unwrap();

        assert!(db.delete_session(&s.id).unwrap(), "there was something to delete");

        // The conversation file and *its* attachments are gone; the neighbour's are not.
        assert!(!db.session_file(&ws.id, &s.id).exists());
        assert!(!mine.exists());
        assert!(db.session_file(&ws.id, &other.id).exists());
        assert!(theirs.exists());
        assert_eq!(db.list_sessions(&ws.id).unwrap().len(), 1);
        assert!(db.load_session(&s.id).unwrap().is_none());

        // Deleting something that is already gone is not an error: the caller wanted it absent.
        assert!(!db.delete_session(&s.id).unwrap());
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn delete_workspace_removes_it_and_all_sessions() {
        let db = Database::new(temp_db("delete")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();
        let mut s = db.create_session(&ws.id, "s").unwrap();
        s.messages.push(Message::user("x"));
        db.save_session(&s).unwrap();

        assert!(db.session_file(&ws.id, &s.id).exists());
        db.delete_workspace(&ws.id).unwrap();

        // The workspace file and its whole session directory are gone.
        assert!(!db.workspace_file(&ws.id).exists());
        assert!(!db.workspace_dir(&ws.id).exists());
        assert!(db.list_workspaces().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn delete_missing_workspace_errors() {
        let db = Database::new(temp_db("delete-missing")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        assert!(matches!(
            db.delete_workspace("nope"),
            Err(DatabaseError::WorkspaceNotFound(_))
        ));
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn create_session_missing_workspace_errors() {
        let db = Database::new(temp_db("sess-missing-ws")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        assert!(matches!(
            db.create_session("missing", "s"),
            Err(DatabaseError::WorkspaceNotFound(_))
        ));
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn load_missing_session_returns_none() {
        let db = Database::new(temp_db("load-missing")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        assert!(db.load_session("missing").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn rename_missing_session_errors() {
        let db = Database::new(temp_db("rename-missing")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        assert!(matches!(db.rename_session("nope", "x"), Err(DatabaseError::SessionNotFound(_))));
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn list_directory_returns_only_visible_directories() {
        // Regression: the listing backs the workspace picker. It returned files too — which the
        // picker rendered as selectable roots, although a workspace root is a directory — and
        // it offered hidden directories, which are never what someone means by "the project
        // directory" (a workspace rooted in `.git` or `.venv` hides the project it belongs to).
        let base = temp_db("dirlist");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("subdir")).unwrap();
        std::fs::create_dir_all(base.join("another")).unwrap();
        std::fs::write(base.join("a.txt"), "hi").unwrap();
        for hidden in [".git", ".venv", ".config"] {
            std::fs::create_dir_all(base.join(hidden)).unwrap();
        }
        std::fs::write(base.join(".hidden-file"), "x").unwrap();

        let entries = Database::list_directory(&base.to_string_lossy()).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["another", "subdir"], "visible directories only, by name");
        assert!(entries.iter().all(|e| !e.path.ends_with("a.txt")));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_hidden_directory_is_recognized_by_its_name() {
        assert!(is_hidden(std::path::Path::new("/home/me/.git")));
        assert!(is_hidden(std::path::Path::new(".venv")));
        assert!(!is_hidden(std::path::Path::new("/home/me/project")));
        // A dot in the middle is not hidden, and `/` has no name to hide.
        assert!(!is_hidden(std::path::Path::new("/home/me/my.project")));
        assert!(!is_hidden(std::path::Path::new("/")));
    }

    #[test]
    fn browse_directory_completes_an_incomplete_name() {
        // The picker's input is a path being typed: `/base/t` is not a directory, but the operator
        // is plainly on their way to `test1`/`test2`, and an empty box helps nobody.
        let base = temp_db("browse");
        let _ = std::fs::remove_dir_all(&base);
        for name in ["test1", "test2", "other", ".config"] {
            std::fs::create_dir_all(base.join(name)).unwrap();
        }
        std::fs::write(base.join("t.txt"), "x").unwrap();
        let base = base.to_string_lossy().into_owned();

        // A directory: its contents, no prefix.
        let browse = Database::browse_directory(&base).unwrap();
        assert!(browse.is_directory && browse.exists);
        assert_eq!(browse.prefix, None);
        assert_eq!(browse.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["other", "test1", "test2"]);

        // A trailing separator is the directory itself, not an incomplete name.
        let browse = Database::browse_directory(&format!("{base}/")).unwrap();
        assert!(browse.is_directory);

        // An incomplete name: the parent's matches, with the typed path reported as absent.
        let browse = Database::browse_directory(&format!("{base}/t")).unwrap();
        assert_eq!(browse.path, base);
        assert_eq!(browse.prefix.as_deref(), Some("t"));
        assert!(!browse.is_directory && !browse.exists);
        assert_eq!(browse.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["test1", "test2"]);
        // The full path is what the picker would select, not just the name.
        assert_eq!(browse.entries[0].path, format!("{base}/test1"));

        // Nothing matches: an empty list, not an error (the operator may be about to create it).
        let browse = Database::browse_directory(&format!("{base}/new_directory")).unwrap();
        assert!(browse.entries.is_empty() && !browse.exists);

        // A *file* exists and is not a directory: the picker must not offer to create it.
        let browse = Database::browse_directory(&format!("{base}/t.txt")).unwrap();
        assert!(browse.exists && !browse.is_directory);
        assert!(browse.entries.is_empty(), "no directory starts with the file's name: {browse:?}");

        // A dot-prefixed prefix is the operator asking for a hidden one.
        let browse = Database::browse_directory(&format!("{base}/.co")).unwrap();
        assert_eq!(browse.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), [".config"]);

        // The parent is not a directory: nothing to suggest, and the caller hears about it.
        assert!(matches!(
            Database::browse_directory(&base).map(|_| ()).map_err(|e| e).and_then(|_| Database::browse_directory("/definitely/not/here-xyz/t")),
            Err(DatabaseError::NotADirectory(_))
        ));
        // The filesystem root is a directory, and the empty path means it (the picker opens there).
        let root = Database::browse_directory("").unwrap();
        assert!(root.is_directory && root.path == "/");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_workspace_root_can_be_created_on_request() {
        let db = Database::new(temp_db("ws-root")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let target = db.root().join("deep").join("nested");

        // Without the flag the root is recorded and **nothing is created** — the operator has not
        // been asked yet, and the API must never make a directory on its own.
        let ws = db.create_workspace("later", &target.to_string_lossy()).unwrap();
        assert!(!target.exists(), "no directory without the confirmation");

        // With the flag the path (and its parents) is created.
        let ws2 = db.create_workspace_with_root("now", &target.to_string_lossy(), true).unwrap();
        assert!(target.is_dir(), "the confirmed root is created");
        assert_eq!(db.list_workspaces().unwrap().len(), 2, "both workspaces are recorded");
        assert_ne!(ws.id, ws2.id);

        // An existing *file* is never turned into a root.
        let file = db.root().join("a-file");
        std::fs::write(&file, "x").unwrap();
        assert!(matches!(
            db.create_workspace_with_root("nope", &file.to_string_lossy(), true),
            Err(DatabaseError::NotADirectory(_))
        ));
        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn list_directory_on_file_errors() {
        let base = temp_db("dirlist-file");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("f.txt"), "x").unwrap();
        assert!(matches!(
            Database::list_directory(&base.join("f.txt").to_string_lossy()),
            Err(DatabaseError::NotADirectory(_))
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn archived_workspace_is_hidden_from_listing() {
        let db = Database::new(temp_db("arch-ws")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("temp", "/temp").unwrap();
        db.set_workspace_visibility(&ws.id, VISIBILITY_ARCHIVED).unwrap();

        let list = db.list_workspaces().unwrap();
        assert!(list.iter().all(|w| w.visibility == VISIBILITY_LISTING));

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn partial_yaml_falls_back_to_defaults() {
        // A session file missing `visibility`/`model` still deserializes.
        let db = Database::new(temp_db("partial")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();
        let s = db.create_session(&ws.id, "partial").unwrap();

        // Overwrite the file with a minimal document: only the fields that must
        // always be present (`id`, `workspace`, `name`, `created`, `messages`),
        // deliberately omitting `visibility` and `model` to check their defaults.
        let minimal = format!(
            "workspace: \"{ws}\"\nid: \"{sid}\"\nname: \"partial\"\ncreated: \"2024-01-01\"\nmessages:\n  - role: user\n    content: hi\n",
            ws = ws.id,
            sid = s.id
        );
        fs::write(db.session_file(&ws.id, &s.id), minimal).unwrap();

        let loaded = db.load_session(&s.id).unwrap().unwrap();
        assert_eq!(loaded.name, "partial");
        assert_eq!(loaded.visibility, VISIBILITY_LISTING);
        assert!(loaded.model.is_none());

        let _ = std::fs::remove_dir_all(&db.root());
    }

    // --- Event-sourced persistence -------------------------------------------------

    use harness_client::api::{FunctionCall, ToolCall};
    use harness_surface::SummaryMeta;

    /// A conversation with a Stage-2 compaction summary node shadowing a range of
    /// earlier nodes — used to prove shadowing references survive fork re-sequencing.
    fn conversation_with_compaction() -> Vec<Event> {
        vec![
            Event::UserMessage { seq: 5, text: "first request".into(), images: Vec::new() },
            Event::AssistantMessage { seq: 6, content: Some("thinking".into()), tool_calls: None },
            Event::CompactionSummary {
                seq: 7,
                id: uuid::Uuid::new_v4(),
                summary: SummaryMeta { range: (5, 6), text: "CHECKPOINT".into(), provider: "fake".into(), model: "m".into(), max_tokens: 10 },
                shadowed_price: 10,
                usage: None,
            },
            Event::UserMessage { seq: 8, text: "follow-up".into(), images: Vec::new() },
        ]
    }

    #[test]
    fn event_log_round_trip_preserves_messages_and_surface() {
        let db = Database::new(temp_db("evt-roundtrip")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();
        let sid = uuid::Uuid::new_v4().to_string();

        // Build a rich conversation (with a compaction) as an event log.
        let mut log = EventLog::new();
        log.append_turn_start(0);
        log.append_user("read the file");
        log.append_assistant(None, Some(vec![ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "read_file".into(), arguments: "{\"path\":\"a\"}".into() },
        }]));
        log.append_tool_result("call-1", "file contents");
        log.append_assistant(Some("done".into()), None);
        let events = log.events().to_vec();

        // Persist it as an event-sourced session.
        let session = Session::from_log(&sid, &ws.id, "s", None, events.clone());
        db.save_session(&session).unwrap();

        // Reload and confirm the durable log round-trips byte-for-byte...
        let loaded = db.load_session(&sid).unwrap().expect("session loaded");
        assert_eq!(loaded.events, events, "the event log survives the round-trip");
        // ...and resolves to the expected transcript (assistant tool-call message kept).
        let resolved = EventLog::from_events(&loaded.events).resolve();
        assert_eq!(resolved.len(), 4);
        assert_eq!(resolved[0], Message::user("read the file"));
        assert_eq!(resolved[2], Message::tool_result("call-1", "file contents"));
        assert_eq!(resolved[3], Message::assistant(Some("done".to_string())));

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn fork_resequences_events_with_shadow_references() {
        let db = Database::new(temp_db("fork-events")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();

        // A conversation with non-contiguous seqs and a compaction summary shadowing
        // a range. Persist it, then fork.
        let events = conversation_with_compaction();
        let expected = EventLog::from_events(&events).resolve();
        let original = Session::from_log(&uuid::Uuid::new_v4().to_string(), &ws.id, "orig", None, events);
        db.save_session(&original).unwrap();

        let fork = db.fork_session(&original.id, "copy").unwrap();
        // The fork is a fresh session sharing the workspace.
        assert_ne!(fork.id, original.id);
        assert_eq!(fork.workspace, ws.id);
        // Re-sequencing puts the log onto a fresh contiguous namespace `0..N-1`.
        assert_eq!(fork.events.iter().map(Event::seq).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        // The shadowing reference survived the re-sequencing: the fork resolves to
        // exactly the same messages as the original.
        let fork_resolved = EventLog::from_events(&fork.events).resolve();
        assert_eq!(fork_resolved, expected);
        // Both sessions coexist under the workspace.
        assert_eq!(db.list_sessions(&ws.id).unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn legacy_session_migrates_on_load() {
        let db = Database::new(temp_db("legacy")).unwrap();
        let _ = std::fs::remove_dir_all(&db.root());
        let ws = db.create_workspace("proj", "/proj").unwrap();
        let sid = uuid::Uuid::new_v4().to_string();

        // A pre-event-sourcing session file: `messages` present, `events` omitted.
        let legacy = format!(
            "workspace: \"{ws}\"\nid: \"{sid}\"\nname: \"legacy\"\ncreated: \"2024-01-01\"\nmessages:\n  - role: user\n    content: hi\n  - role: assistant\n    content: hello\nvisibility: listing\n",
            ws = ws.id,
            sid = sid
        );
        fs::write(db.session_file(&ws.id, &sid), legacy).unwrap();

        let loaded = db.load_session(&sid).unwrap().unwrap();
        // Migration ran during load, so the transcript is preserved AND the log is now
        // populated. The two are consistent with each other.
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0], Message::user("hi"));
        assert_eq!(loaded.messages[1], Message::assistant(Some("hello".to_string())));
        assert_eq!(loaded.events.len(), 2);
        assert_eq!(loaded.events.iter().map(Event::seq).collect::<Vec<_>>(), vec![0, 1]);

        // A subsequent save writes the event log to disk, so the session is no longer
        // legacy on its next load.
        db.save_session(&loaded).unwrap();
        let reloaded = db.load_session(&sid).unwrap().unwrap();
        assert_eq!(reloaded.events.len(), 2);
        assert_eq!(reloaded.events, loaded.events);

        let _ = std::fs::remove_dir_all(&db.root());
    }

    #[test]
    fn model_settings_round_trip_upsert_and_remove() {
        let root = temp_db("models-settings");
        let _ = fs::remove_dir_all(&root);
        let db = Database::new(&root).unwrap();

        // A missing file is an empty document — the feature is opt-in.
        assert_eq!(db.load_model_settings().unwrap(), ModelSettings::default());
        assert_eq!(db.model_context_length("local", "gpt-4o"), None);
        assert_eq!(db.model_vision("local", "gpt-4o"), None);
        assert!(db.providers().is_empty());
        assert!(!db.model_settings_file().exists());

        // Declare two providers, one with a key reference and one open.
        db.upsert_provider(Provider {
            id: "local".into(),
            name: "Local llama.cpp".into(),
            base_url: "http://127.0.0.1:1234/v1".into(),
            api_key: None,
        })
        .unwrap();
        db.upsert_provider(Provider {
            id: "openrouter".into(),
            name: String::new(),
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: Some("${OPENROUTER_API_KEY}".into()),
        })
        .unwrap();

        let settings = db.load_model_settings().unwrap();
        assert_eq!(settings.providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["local", "openrouter"]);
        assert_eq!(settings.provider("local").unwrap().label(), "Local llama.cpp");
        // A blank name is not a name: the label falls back to the id.
        assert_eq!(settings.provider("openrouter").unwrap().label(), "openrouter");
        assert_eq!(settings.provider("openrouter").unwrap().api_key.as_deref(), Some("${OPENROUTER_API_KEY}"));

        db.upsert_model_setting(ModelSetting {
            provider: "local".into(),
            id: "gpt-4o".into(),
            context_length: Some(128_000),
            vision: Some(true),
        })
        .unwrap();
        db.upsert_model_setting(ModelSetting {
            provider: "openrouter".into(),
            id: "gpt-4o".into(),
            context_length: Some(400_000),
            vision: None,
        })
        .unwrap();

        // The file is exactly `models-settings.yml` under the database root.
        assert_eq!(db.model_settings_file(), root.join("models-settings.yml"));
        assert!(db.model_settings_file().exists());

        let settings = db.load_model_settings().unwrap();
        assert_eq!(settings.models.len(), 2);
        assert_eq!(settings.context_length("local", "gpt-4o"), Some(128_000));
        assert_eq!(settings.vision("local", "gpt-4o"), Some(true));
        // The same model id on another provider keeps its own settings: provider + id is the key.
        assert_eq!(settings.context_length("openrouter", "gpt-4o"), Some(400_000));
        assert_eq!(settings.vision("openrouter", "gpt-4o"), None, "an unset vision stays unset");
        assert_eq!(settings.context_length("local", "nope"), None);
        assert_eq!(settings.models_for("local").len(), 1);

        // Upsert replaces in place, preserving the order.
        db.upsert_model_setting(ModelSetting {
            provider: "local".into(),
            id: "gpt-4o".into(),
            context_length: Some(64_000),
            vision: Some(false),
        })
        .unwrap();
        let settings = db.load_model_settings().unwrap();
        assert_eq!(settings.models.len(), 2, "the same (provider, id) replaces rather than appends");
        assert_eq!(settings.models[0].provider, "local");
        assert_eq!(settings.context_length("local", "gpt-4o"), Some(64_000));
        assert_eq!(settings.vision("local", "gpt-4o"), Some(false));

        // Remove drops just that entry.
        let after = db.remove_model_setting("local", "gpt-4o").unwrap();
        assert_eq!(after.models.len(), 1);
        assert_eq!(db.model_context_length("local", "gpt-4o"), None);
        assert_eq!(db.model_context_length("openrouter", "gpt-4o"), Some(400_000));

        // Removing a provider takes its models with it, so nothing points at a provider that is gone.
        let after = db.remove_provider("openrouter").unwrap();
        assert!(after.providers.iter().all(|p| p.id != "openrouter"));
        assert!(after.models.is_empty(), "the removed provider's models go with it");
        assert_eq!(db.model_context_length("openrouter", "gpt-4o"), None);
        assert!(db.provider("local").is_some());

        let _ = fs::remove_dir_all(&db.root());
    }

    #[test]
    fn path_restrictions_round_trip_and_file_name() {
        let root = temp_db("path-restrictions");
        let _ = fs::remove_dir_all(&root);
        let db = Database::new(&root).unwrap();

        // A missing file is the empty (default) policy — opt-in again.
        assert_eq!(db.load_path_restrictions().unwrap(), PathRestrictions::default());
        assert!(db.load_path_restrictions().unwrap().is_empty());
        assert!(!db.path_restrictions_file().exists());

        let saved = PathRestrictions {
            blocked: vec!["/".into(), "/home/me/private".into()],
            allow_read: vec!["/home/me/docs".into()],
            allow_list_only: true,
        };
        db.save_path_restrictions(&saved).unwrap();

        // The file is exactly `path-restrictions.yml` under the database root.
        assert_eq!(db.path_restrictions_file(), root.join("path-restrictions.yml"));
        assert!(db.path_restrictions_file().exists());
        assert_eq!(db.load_path_restrictions().unwrap(), saved, "the document round-trips");
        assert!(!db.load_path_restrictions().unwrap().is_empty());

        let _ = fs::remove_dir_all(&db.root());
    }

    #[test]
    fn the_custom_system_prompt_round_trips_and_clears() {
        let root = temp_db("system-prompt");
        let _ = fs::remove_dir_all(&root);
        let db = Database::new(&root).unwrap();

        // Nothing saved: the caller uses the built-in default.
        assert_eq!(db.load_system_prompt().unwrap(), None);
        assert!(!db.system_prompt_file().exists());

        db.save_system_prompt(Some("  Be terse.  ")).unwrap();
        assert_eq!(db.system_prompt_file(), root.join("system-prompt.yml"));
        assert_eq!(db.load_system_prompt().unwrap().as_deref(), Some("Be terse."), "trimmed and round-tripped");

        // A blank prompt is "no custom prompt", not an empty system message.
        db.save_system_prompt(Some("   ")).unwrap();
        assert_eq!(db.load_system_prompt().unwrap(), None);
        assert!(!db.system_prompt_file().exists(), "a blank prompt clears the file");

        // …and so is an explicit reset.
        db.save_system_prompt(Some("something")).unwrap();
        db.save_system_prompt(None).unwrap();
        assert_eq!(db.load_system_prompt().unwrap(), None);
        assert!(!db.system_prompt_file().exists());
        // Clearing twice is fine (the file is already gone).
        db.save_system_prompt(None).unwrap();

        let _ = fs::remove_dir_all(&db.root());
    }

    #[test]
    fn transcriber_settings_round_trip_with_local_whisper_defaults() {
        let root = temp_db("transcriber-settings");
        let _ = fs::remove_dir_all(&root);
        let db = Database::new(&root).unwrap();

        // Nothing saved: the local whisper.cpp server is the default target.
        assert_eq!(
            db.load_transcriber_settings().unwrap(),
            TranscriberSettings { enabled: true, url: DEFAULT_TRANSCRIBER_URL.into() }
        );
        assert!(!db.transcriber_settings_file().exists());

        let saved = TranscriberSettings { enabled: false, url: "http://192.0.2.5:1929/".into() };
        db.save_transcriber_settings(&saved).unwrap();
        assert_eq!(db.transcriber_settings_file(), root.join("transcriber-settings.yml"));
        assert!(db.transcriber_settings_file().exists());
        assert_eq!(db.load_transcriber_settings().unwrap(), saved);

        let _ = fs::remove_dir_all(&db.root());
    }

    #[test]
    fn skills_persist_as_yaml_beside_markdown_documents() {
        let root = temp_db("skills");
        let _ = fs::remove_dir_all(&root);
        let db = Database::new(&root).unwrap();

        // The enablement is **one** YAML file for the whole deployment, and an absent one
        // means "nothing enabled": the library is global, not per workspace.
        assert_eq!(db.load_skills_settings().unwrap(), SkillsSettings::default());
        assert!(db.enabled_skills().is_empty());
        db.set_skill_enabled("code-review", true).unwrap();
        db.set_skill_enabled("deploy", true).unwrap();
        assert_eq!(db.skills_settings_file(), root.join("skills-settings.yml"));
        let text = fs::read_to_string(db.skills_settings_file()).unwrap();
        assert!(text.contains("code-review"), "a readable YAML list: {text}");
        let reopened = Database::new(&root).unwrap();
        assert_eq!(
            reopened.enabled_skills().into_iter().collect::<Vec<_>>(),
            ["code-review", "deploy"],
            "sorted and durable"
        );
        // Disabling removes the name from the one set.
        reopened.set_skill_enabled("deploy", false).unwrap();
        assert_eq!(reopened.enabled_skills().into_iter().collect::<Vec<_>>(), ["code-review"]);

        // Skill documents are *markdown*: a bundle and a flat file, discovered by layout.
        db.write_skill_document("code-review", "---\nname: code-review\ndescription: A review.\n---\n\nBody.\n").unwrap();
        fs::create_dir_all(db.skills_dir().join("nested")).unwrap();
        fs::write(db.skills_dir().join("nested/ignore.md"), "not a skill").unwrap();
        fs::write(db.skills_dir().join("flat.md"), "---\nname: flat\ndescription: Flat.\n---\n\nBody.\n").unwrap();
        let documents = db.skill_documents();
        let names: Vec<&str> = documents.iter().map(|document| document.name.as_str()).collect();
        assert_eq!(names, ["code-review", "flat"], "bundles and flat files, not nested files");
        assert!(documents[0].bundle && !documents[1].bundle);
        let text = db.read_skill_document(&documents[0]).unwrap();
        assert!(text.contains("Body."));
        db.remove_skill_document("flat").unwrap();
        assert_eq!(db.skill_documents().len(), 1);

        // Pending proposals are YAML files under `pending-skills/`.
        let proposal = PendingSkill {
            name: "docker-multi-stage".into(),
            description: "Optimized multi-stage Dockerfile workflow.".into(),
            when_to_use: Some("When containerizing.".into()),
            instructions: "1. Build.".into(),
            rationale: Some("Smaller images.".into()),
            generated: "2026-09-13 00:00:00 UTC".into(),
        };
        db.save_pending_skill(&proposal).unwrap();
        assert_eq!(db.pending_skills_dir(), root.join("pending-skills"));
        assert!(db.pending_skills_dir().join("docker-multi-stage.yml").is_file());
        let listed = Database::new(&root).unwrap().list_pending_skills();
        assert_eq!(listed, vec![proposal], "the proposal round-trips through YAML");
        db.remove_pending_skill("docker-multi-stage").unwrap();
        assert!(db.list_pending_skills().is_empty());
        // Removing a proposal that is not there is fine.
        db.remove_pending_skill("docker-multi-stage").unwrap();

        let _ = fs::remove_dir_all(&db.root());
    }

    #[test]
    fn mcp_servers_are_declared_in_one_yaml_file() {
        let root = temp_db("mcp");
        let _ = fs::remove_dir_all(&root);
        let db = Database::new(&root).unwrap();

        // A missing file is "no servers declared", not an error.
        assert_eq!(db.load_mcp_servers().unwrap(), McpServers::default());

        // A declaration round-trips through YAML with the defaults filled in.
        let declared = McpServerConfig {
            id: "github-tools".into(),
            server_name: "github".into(),
            enabled: true,
            transport: "stdio".into(),
            command: Some("npx".into()),
            args: vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
            cwd: None,
            env: BTreeMap::from([("GITHUB_TOKEN".to_string(), "${GITHUB_TOKEN}".to_string())]),
            url: None,
            headers: BTreeMap::new(),
            tool_call_timeout_ms: 60_000,
            fail_on_startup_error: false,
            reconnect: McpReconnectConfig::default(),
        };
        let all = db.upsert_mcp_server(&declared).unwrap();
        assert_eq!(all.servers, vec![declared.clone()]);
        assert_eq!(db.mcp_servers_file(), root.join("mcp-servers.yml"));
        let text = fs::read_to_string(db.mcp_servers_file()).unwrap();
        assert!(text.contains("serverName: github"), "readable YAML: {text}");
        assert!(text.contains("toolCallTimeoutMs: 60000"));
        assert!(text.contains("initialDelayMs: 500"), "the reconnect defaults are written: {text}");

        // A hand-written file may omit everything but the two identities: the defaults are
        // exactly the spec's, and a minimal declaration is still a valid one.
        fs::write(
            db.mcp_servers_file(),
            "servers:\n  - id: minimal\n    serverName: tiny\n    transport: http\n    url: http://127.0.0.1:9/mcp\n",
        )
        .unwrap();
        let minimal = Database::new(&root).unwrap().load_mcp_servers().unwrap();
        assert_eq!(minimal.servers.len(), 1);
        assert_eq!(minimal.servers[0].tool_call_timeout_ms, 60_000);
        assert!(minimal.servers[0].enabled, "a server is enabled unless it says otherwise");
        assert!(minimal.servers[0].reconnect.enabled);
        assert_eq!(minimal.servers[0].reconnect.max_attempts, 10);

        // An upsert replaces in place; a delete forgets (and deleting what is gone is fine).
        db.save_mcp_servers(&McpServers { servers: vec![declared.clone()] }).unwrap();
        let mut edited = declared.clone();
        edited.tool_call_timeout_ms = 120_000;
        db.upsert_mcp_server(&edited).unwrap();
        db.upsert_mcp_server(&McpServerConfig { id: "other".into(), server_name: "other".into(), transport: "stdio".into(), command: Some("run".into()), ..declared.clone() })
            .unwrap();
        let all = db.load_mcp_servers().unwrap();
        assert_eq!(
            all.servers.iter().map(|server| server.id.as_str()).collect::<Vec<_>>(),
            ["github-tools", "other"],
            "an edit keeps its position; a new one appends"
        );
        assert_eq!(all.servers[0].tool_call_timeout_ms, 120_000);
        assert_eq!(db.remove_mcp_server("other").unwrap().servers.len(), 1);
        db.remove_mcp_server("other").unwrap();

        // Attachments (an MCP tool's image blocks) are content-addressed per session.
        assert_eq!(db.mcp_attachments_dir(), root.join("mcp-attachments"));
        let first = db.write_mcp_attachment("session-1", b"\x89PNG\r\n\x1a\n", "png").unwrap();
        assert!(first.is_file());
        assert_eq!(first.extension().and_then(|ext| ext.to_str()), Some("png"));
        assert_eq!(first.parent().unwrap(), root.join("mcp-attachments/session-1"));
        assert_eq!(db.write_mcp_attachment("session-1", b"\x89PNG\r\n\x1a\n", "png").unwrap(), first, "the same bytes are stored once");
        let shared = db.write_mcp_attachment("", b"bytes", "").unwrap();
        assert_eq!(shared.parent().unwrap(), root.join("mcp-attachments/shared"));
        assert_eq!(shared.extension().and_then(|ext| ext.to_str()), Some("bin"));

        let _ = fs::remove_dir_all(&db.root());
    }
}
