//! # harness-filesystem-tools
//!
//! Concrete tools that *do the work* the agent asks for. `harness-client` knows
//! how to register, execute, track, cancel, time, and parallelise tools — but it
//! does not know *what* a tool does. This crate supplies the first concrete family
//! of tools and is where more get added later.
//!
//! `handyman-harness` calls [`filesystem_tools`] to obtain a ready-to-register set of
//! [`Tool`](harness_tools::Tool)s and hands them to `harness-client`.
//!
//! ## The observation policy (`read` → `write` / `edit`)
//!
//! Filesystem mutations are gated by a per-session **observation policy**
//! ([`ObservedState`]) so the agent cannot blindly overwrite a file it has not
//! observed in its current state this session:
//!
//! - **Unseen** files can only be **created** (`write` authorises `createIfAbsent`);
//!   `edit` on an unseen path fails with `FS_NOT_OBSERVED`.
//! - **Absent** paths (a prior `read` reported "not found") can only be **created**;
//!   `edit` fails with `FS_NOT_FOUND`.
//! - **Present** files remember their current [`FsVersion`] token. `write` replaces
//!   atomically only if the disk version still matches (`replaceIfVersion`); a
//!   concurrent external change fails with `FS_STALE_VERSION`. `edit` guards the
//!   same token before matching text.
//!
//! The state is per-`session_id` (resolved from the [`ToolContext::caller`], exactly
//! like the goal tools resolve the session's [`GoalSystem`](harness_goals::GoalSystem));
//! the [`FileSystemState`] registry is built once and shared by the orchestrator.
//!
//! Writes and edits commit atomically by staging a sibling `.path.tmp.<id>` file and
//! renaming it into place, so a crash never leaves a half-written file.
//!
//! **`str_replace_editor`** is a single-tool modality (spec §3.7) that folds view /
//! create / str_replace / insert into one tool, reusing the same write-intent matrix
//! and edit guards above: `create` is a guarded createIfAbsent write, `str_replace`
//! is a unique-match edit, `insert` reuses the observe-present guard, and `view`
//! renders line-numbered text (or lists a directory).
//!
//! **Discovery tools** (`glob`, `grep`) are read-only siblings of `read`. `glob` lists
//! files matching a glob pattern (VCS directories excluded, capped, sorted by
//! modification time) and `grep` searches file contents with a regular expression
//! (ripgrep-backed, grouped by file). Neither mutates the observed state, so they take
//! only a `root` — no [`FileSystemState`].
//!
//! **`read_image`** (spec §3.4) returns visual multimodal content for an image. It is
//! read-only (no [`FileSystemState`]) and gated by the caller's session model route
//! declaring **vision input capability** — enforced by the [`ModelCapabilityResolver`]
//! *before* any bytes are read. On success it inspects the file's magic bytes (PNG /
//! JPEG / GIF / WebP), enforces an image byte ceiling, and returns a structured
//! visual-attachment block.

use harness_sandbox::{policy_snapshot, PathAccess, PathPolicy, SharedPathPolicy};
use harness_tools::{Tool, ToolBuilder, ToolError, ToolOptions};
use std::collections::HashMap;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The registered name of the file-reading tool.
pub const READ_FILE_TOOL_NAME: &str = "read";
/// The registered name of the file-writing tool.
pub const WRITE_FILE_TOOL_NAME: &str = "write";
/// The registered name of the file-editing tool.
pub const EDIT_FILE_TOOL_NAME: &str = "edit";
/// The registered name of the file-discovery `glob` tool.
pub const GLOB_TOOL_NAME: &str = "glob";
/// The registered name of the file-content `grep` tool.
pub const GREP_TOOL_NAME: &str = "grep";
/// The registered name of the unified `str_replace_editor` tool.
pub const STR_REPLACE_EDITOR_TOOL_NAME: &str = "str_replace_editor";
/// The registered name of the image-reading tool.
pub const READ_IMAGE_TOOL_NAME: &str = "read_image";

/// Default **and maximum** number of lines one `read` returns: the window's `limit`, and the
/// largest `limit` a caller may ask for.
const READ_LIMIT: usize = 2000;
/// Maximum characters returned for a single file line before it is truncated.
const READ_MAX_LINE_LENGTH: usize = 2000;
/// Maximum bytes of content one `read` returns for the lines it selected.
///
/// A read is a **window**, and the window is bounded here so a single call cannot fill the
/// context on its own — the same reason the context policy prunes a tool result's middle. Keeping
/// the cap under that pruning threshold means a window arrives whole: the model gets the lines it
/// asked for, not the first and last thousand characters of them.
const READ_MAX_BYTES: usize = 48 * 1024;
/// Maximum paths a single `glob` call returns (spec: `GLOB_MAX_RESULTS`).
const GLOB_MAX_RESULTS: usize = 100;
/// Maximum matches a single `grep` call returns (spec: `GREP_MAX_MATCHES`).
const GREP_MAX_MATCHES: usize = 250;
/// Maximum bytes retained for a single matched `grep` line (spec: `GREP_MAX_LINE_BYTES`).
const GREP_MAX_LINE_BYTES: usize = 2000;

// --- File version tokens -----------------------------------------------------

/// An opaque freshness identifier owned by the backend, derived from a file's stat
/// metadata (see the spec: `FsVersion = Hash(dev, ino, mtime_sec, mtime_nsec, size)`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsVersion(pub String);

impl FsVersion {
    /// The raw hex token.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn unique_suffix() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos}-{n}")
}

/// Compute a [`FsVersion`] from a file's metadata.
pub fn version_of(metadata: &std::fs::Metadata) -> FsVersion {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    metadata.dev().hash(&mut hasher);
    metadata.ino().hash(&mut hasher);
    if let Ok(modified) = metadata.modified() {
        if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
            duration.as_secs().hash(&mut hasher);
            duration.as_nanos().hash(&mut hasher);
        }
    }
    metadata.len().hash(&mut hasher);
    FsVersion(format!("{:016x}", hasher.finish()))
}

/// The disk version of `path`, if it exists and is stat-able.
fn current_version(base: &Path, path: &str) -> Option<FsVersion> {
    std::fs::metadata(base.join(path)).ok().map(|m| version_of(&m))
}

// --- Observation policy ------------------------------------------------------

/// What the agent last observed about a path this session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    /// Never read in this session.
    Unseen,
    /// A prior `read` reported the path does not exist.
    Absent,
    /// A prior `read` succeeded; carries the version token observed.
    Present(FsVersion),
}

impl Observation {
    /// Whether the path was ever read (absent or present) — i.e. not `Unseen`.
    pub fn is_observed(&self) -> bool {
        !matches!(self, Observation::Unseen)
    }
}

/// Per-session record of what the agent has observed, keyed by canonical path.
///
/// Cheaply cloneable (`Arc`-backed) so a clone can be handed to a tool call, exactly
/// like the goal system handle. A clone and the original observe the same records.
#[derive(Clone, Default)]
pub struct ObservedState {
    inner: Arc<Mutex<HashMap<PathBuf, Observation>>>,
}

impl ObservedState {
    /// A fresh, empty observation record set.
    pub fn new() -> Self {
        ObservedState::default()
    }

    /// Canonicalise a `base` + `path` pair into a stable key shared by every tool.
    /// Lexical only (no filesystem access) so unseen/absent paths still key
    /// consistently with the ones that were read.
    fn key(base: &Path, path: &str) -> PathBuf {
        let joined = base.join(path);
        let text = joined.to_string_lossy();
        let mut segments: Vec<&str> = text.split('/').collect();
        segments.retain(|s| !s.is_empty() && *s != ".");
        let mut resolved: Vec<&str> = Vec::with_capacity(segments.len());
        for s in segments {
            if s == ".." {
                resolved.pop();
            } else {
                resolved.push(s);
            }
        }
        PathBuf::from(resolved.join("/"))
    }

    /// Record what the agent observed about `path` (relative to `base`).
    pub fn record(&self, base: &Path, path: &str, observation: Observation) {
        let key = Self::key(base, path);
        self.inner.lock().expect("observed-state mutex poisoned").insert(key, observation);
    }

    /// The version token the agent last observed for `path`, if any.
    pub fn observed_version(&self, base: &Path, path: &str) -> Option<FsVersion> {
        let key = Self::key(base, path);
        self.inner.lock().expect("observed-state mutex poisoned").get(&key).and_then(|o| match o {
            Observation::Present(v) => Some(v.clone()),
            _ => None,
        })
    }

    /// The agent's last observation of `path`.
    pub fn observation(&self, base: &Path, path: &str) -> Observation {
        let key = Self::key(base, path);
        self.inner
            .lock()
            .expect("observed-state mutex poisoned")
            .get(&key)
            .cloned()
            .unwrap_or(Observation::Unseen)
    }
}

/// A shared, per-session registry of [`ObservedState`]s, keyed by the caller's
/// `session_id`. Cheaply cloneable so the closure handed to each tool call can be
/// cloned per call (mirroring `harness-goals`' [`GoalSystemResolver`]).
#[derive(Clone, Default)]
pub struct FileSystemState {
    sessions: Arc<Mutex<HashMap<String, ObservedState>>>,
}

impl FileSystemState {
    /// A fresh, empty shared registry. Built once and shared by the orchestrator.
    pub fn new() -> Self {
        FileSystemState::default()
    }

    /// The observed-state set for `session_id`, creating an empty one on first use.
    pub fn state_for(&self, session_id: &str) -> ObservedState {
        let mut guard = self.sessions.lock().expect("observed-state registry mutex poisoned");
        guard.entry(session_id.to_string()).or_default().clone()
    }
}

/// A resolver the tools capture to find a session's [`ObservedState`] from its id.
/// The orchestrator builds one shared resolver (like
/// [`harness_goals::GoalSystemResolver`]); this is the filesystem analogue used by
/// [`filesystem_tools`].
pub type FileSystemStateResolver = Arc<dyn Fn(&str) -> Option<FileSystemState> + Send + Sync>;

/// Answers whether the sandbox's **built-in home rule** applies to one session's file tools
/// (`specs/full-access-specs.md` §2.8).
///
/// The rule is not the operator's: it exists because a *sandboxed* command must not read a person's
/// documents, and a workspace that runs as the operator has no sandbox to have it. The operator's own
/// `path-restrictions.yml` is untouched by this — a file called *path restrictions* is an explicit
/// rule, and silently ignoring it would be the worst kind of surprise; the two are separate questions
/// and this answers only the built-in one.
///
/// `true` (and no resolver at all) means the rule applies, which is the fail-closed direction for a
/// caller that cannot tell.
pub type PrivateHomesResolver = Arc<dyn Fn(&str) -> bool + Send + Sync>;

// --- Atomic commit -----------------------------------------------------------

/// Commit `content` to `full` through a staged temp file in the same directory.
///
/// `tool` is the tool the caller is *running*: the staging file is shared by `write`,
/// `edit` and `str_replace_editor`, and a failure has to name the tool the model actually
/// called — a `write` that could not stage its temp file used to report
/// `Error running tool 'edit'`, which reads like a different tool failed.
fn atomic_write(tool: &str, full: &Path, content: &str) -> Result<(), ToolError> {
    let parent = full.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let fname = full.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let tmp = parent.join(format!(".{fname}.tmp.{uniq}", uniq = unique_suffix()));
    {
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| ToolError::new(tool, format!("cannot stage '{path}': {e}{hint}", path = tmp.display(), hint = write_hint(&e))))?;
        file.write_all(content.as_bytes()).map_err(|e| ToolError::new(tool, format!("cannot write '{path}': {e}", path = tmp.display())))?;
        file.sync_all().ok();
    }
    std::fs::rename(&tmp, full).map_err(|e| ToolError::new(tool, format!("cannot commit '{path}': {e}", path = full.display())))
}

/// A hint for the two staging failures an operator actually has to act on.
///
/// `Read-only file system` and `Permission denied` are both bare `io::Error`s that name no
/// cause: the usual ones are a workspace on a read-only mount (a `ro` bind mount, a
/// container's filesystem) and a workspace the harness's user cannot write.
fn write_hint(err: &std::io::Error) -> &'static str {
    match err.kind() {
        std::io::ErrorKind::ReadOnlyFilesystem => " (the workspace directory is on a read-only filesystem)",
        std::io::ErrorKind::PermissionDenied => " (the workspace directory is not writable by the harness)",
        _ => "",
    }
}

// --- Pure read/write/edit ----------------------------------------------------

/// Read a **window** of a file's contents, returning line-numbered content or a descriptive error.
///
/// `offset` is the 1-based first line to return (default 1) and `limit` the number of lines
/// (default [`READ_LIMIT`], which is also the largest accepted). The file itself may be any size:
/// lines are streamed and only the window is kept, so a file too large to display whole is still
/// *readable* — that is the point of the window.
///
/// The window ends at end of file, at `limit`, or at [`READ_MAX_BYTES`]; when lines remain, the
/// result says which lines it showed and **how to continue**, so a caller never has to guess. A
/// single line longer than [`READ_MAX_LINE_LENGTH`] is truncated with a marker.
///
/// Does **not** touch the observation policy; the tool wrapper records the outcome (a windowed read
/// still observes the whole file, because the guard is about the file's version, not about how much
/// of it the caller saw).
pub fn run_read_file(base: &Path, path: &str, offset: Option<usize>, limit: Option<usize>) -> harness_tools::ToolResult {
    if path.trim().is_empty() {
        return Err(ToolError::new(READ_FILE_TOOL_NAME, "missing required argument \"path\""));
    }
    if let Some(offset) = offset {
        if offset == 0 {
            return Err(ToolError::new(READ_FILE_TOOL_NAME, "offset must be a positive integer"));
        }
    }
    let limit = limit.unwrap_or(READ_LIMIT);
    if limit == 0 || limit > READ_LIMIT {
        return Err(ToolError::new(
            READ_FILE_TOOL_NAME,
            format!("limit must be between 1 and {READ_LIMIT}"),
        ));
    }
    let offset = offset.unwrap_or(1);

    let full_path = base.join(path);
    let metadata = match std::fs::metadata(&full_path) {
        Ok(m) => m,
        Err(err) => {
            let kind = if err.kind() == std::io::ErrorKind::NotFound { "No such file" } else { "Cannot access file" };
            return Err(ToolError::new(READ_FILE_TOOL_NAME, format!("{kind} '{path}': {err}")));
        }
    };

    if metadata.is_dir() {
        return Err(ToolError::new(READ_FILE_TOOL_NAME, format!("'{path}' is a directory, not a file")));
    }

    let file = match std::fs::File::open(&full_path) {
        Ok(file) => file,
        Err(err) => return Err(ToolError::new(READ_FILE_TOOL_NAME, format!("could not read '{path}': {err}"))),
    };
    let mut reader = std::io::BufReader::new(file);
    let mut out = format!("Read '{path}':\n");
    let mut line = String::new();
    let mut number = 0usize;
    let mut first_shown = 0usize;
    let mut shown = 0usize;
    let mut bytes = 0usize;
    let mut more = false;
    loop {
        line.clear();
        match std::io::BufRead::read_line(&mut reader, &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            // A file that is not UTF-8 cannot be shown line by line, and the window does not change
            // that: the whole read is refused, naming the size the caller asked about.
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                return Err(ToolError::new(
                    READ_FILE_TOOL_NAME,
                    format!("'{path}' could not be read as UTF-8 ({} bytes)", metadata.len()),
                ));
            }
            Err(err) => return Err(ToolError::new(READ_FILE_TOOL_NAME, format!("could not read '{path}': {err}"))),
        }
        number += 1;
        if number < offset {
            continue;
        }
        let rendered = capped_read_line(&line);
        if shown >= limit || bytes + rendered.len() > READ_MAX_BYTES {
            // The window is full and this line is one of the lines it did not show.
            more = true;
            break;
        }
        if shown == 0 {
            first_shown = number;
        }
        out.push_str(&format!("{number:>3}│{rendered}"));
        bytes += rendered.len();
        shown += 1;
    }

    if shown == 0 {
        // An empty file has no lines to show; an offset past the last one is a caller mistake worth
        // naming (with the line count, so the fix is obvious).
        if offset > 1 && number > 0 {
            return Err(ToolError::new(
                READ_FILE_TOOL_NAME,
                format!("offset {offset} is out of range for '{path}' ({number} lines)"),
            ));
        }
        return Ok(out);
    }
    if more {
        let last = first_shown + shown - 1;
        out.push_str(&format!(
            "\n(Output capped. Showing lines {first_shown}-{last}. Use offset={} to continue.)\n",
            last + 1
        ));
    }
    Ok(out)
}

/// One file line as the read rendering shows it: capped at [`READ_MAX_LINE_LENGTH`], with its
/// newline kept (a final line without one stays without one).
fn capped_read_line(line: &str) -> String {
    match line.strip_suffix('\n') {
        Some(content) => format!("{}\n", truncate_line_bytes(content, READ_MAX_LINE_LENGTH)),
        None => truncate_line_bytes(line, READ_MAX_LINE_LENGTH),
    }
}

/// Apply the write-intent matrix against the observed state and commit.
///
/// Returns the human result (`Created` / `Updated`) or a policy error:
/// `FS_NOT_OBSERVED` (unseen existing file), `FS_STALE_VERSION` (external change),
/// or a tool error for I/O failures.
fn run_write_file(base: &Path, path: &str, content: &str, state: &ObservedState) -> harness_tools::ToolResult {
    if path.trim().is_empty() {
        return Err(ToolError::new(WRITE_FILE_TOOL_NAME, "missing required argument \"path\""));
    }
    let full_path = base.join(path);
    let key_exists = std::fs::metadata(&full_path).is_ok();
    let observed = state.observed_version(base, path);

    // Replace only when the file the agent last read still matches its version.
    if let Some(version) = observed {
        if key_exists {
            let disk = current_version(base, path).unwrap();
            if disk != version {
                return Err(ToolError::new(
                    WRITE_FILE_TOOL_NAME,
                    format!("cannot overwrite '{path}': the file changed on disk since it was read; re-read the file before writing"),
                ));
            }
        }
        // Observed-present but externally removed: behave like a fresh create.
    } else if key_exists {
        // Unseen or absent, but the file exists now: the agent must read it first.
        return Err(ToolError::new(
            WRITE_FILE_TOOL_NAME,
            format!("cannot overwrite unread file '{path}': read it first"),
        ));
    }

    atomic_write(WRITE_FILE_TOOL_NAME, &full_path, content)?;
    if let Some(v) = current_version(base, path) {
        state.record(base, path, Observation::Present(v));
    }

    if key_exists {
        Ok(format!("Updated file '{path}'."))
    } else {
        Ok(format!("Created file '{path}'."))
    }
}

/// Apply the edit guard against the observed state and commit atomically.
fn run_edit_file(base: &Path, path: &str, old: &str, new: &str, replace_all: bool, state: &ObservedState) -> harness_tools::ToolResult {
    if path.trim().is_empty() {
        return Err(ToolError::new(EDIT_FILE_TOOL_NAME, "missing required argument \"path\""));
    }
    if old.trim().is_empty() {
        return Err(ToolError::new(EDIT_FILE_TOOL_NAME, "missing required argument \"old_string\""));
    }

    let full_path = base.join(path);

    // Edit authority: the file must have been observed as present with a live version.
    match state.observation(base, path) {
        Observation::Unseen => {
            return Err(ToolError::new(EDIT_FILE_TOOL_NAME, format!("edit requires reading '{path}' first")));
        }
        Observation::Absent => {
            return Err(ToolError::new(EDIT_FILE_TOOL_NAME, format!("cannot edit '{path}': not found")));
        }
        Observation::Present(version) => {
            // Guard the version: refuse if the file changed on disk since it was read.
            let disk = current_version(base, path).ok_or_else(|| {
                ToolError::new(EDIT_FILE_TOOL_NAME, format!("cannot edit '{path}': the file disappeared from disk while reading"))
            })?;
            if disk != version {
                return Err(ToolError::new(
                    EDIT_FILE_TOOL_NAME,
                    format!("cannot edit '{path}': file has been modified since it was read; re-read the file before editing"),
                ));
            }
        }
    }

    let contents = std::fs::read_to_string(&full_path).map_err(|e| ToolError::new(EDIT_FILE_TOOL_NAME, format!("could not read '{path}': {e}")))?;
    let occurrences = count_matches(&contents, old);

    if occurrences == 0 {
        return Err(ToolError::new(EDIT_FILE_TOOL_NAME, format!("could not find {old:?} in '{path}'")));
    }
    if occurrences > 1 && !replace_all {
        return Err(ToolError::new(
            EDIT_FILE_TOOL_NAME,
            format!("found {occurrences} occurrences of {old:?} in '{path}'; provide more surrounding lines to make it unique, or set replace_all"),
        ));
    }

    let replaced = if replace_all {
        contents.replace(old, new)
    } else {
        // Exactly one occurrence — replace only the first.
        contents.replacen(old, new, 1)
    };

    atomic_write(EDIT_FILE_TOOL_NAME, &full_path, &replaced)?;
    if let Some(v) = current_version(base, path) {
        state.record(base, path, Observation::Present(v));
    }

    Ok(format!("The file {path} has been updated successfully."))
}

/// Context lines a hunk carries on each side of a change (the reference's `DIFF_CONTEXT`).
const DIFF_CONTEXT: usize = 3;

/// The largest diff card a mutation reports, in bytes of old+new hunk text.
///
/// A tool call's result metadata is persisted with the session, so an overwrite of a big file (our
/// `write` is how the agent lays a whole file down) would otherwise store the file twice. Past this
/// bound the card falls back to the caller's arguments, which the browser already has.
const DIFF_META_MAX_BYTES: usize = 24 * 1024;

/// One applied change, as the browser's diff card draws it: the path, the removed side (`None`
/// when nothing was there) and the added side. Serialized in the reference's shape so the two
/// implementations' cards read the same.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct AppliedDiff {
    path: String,
    #[serde(rename = "oldText")]
    old_text: Option<String>,
    #[serde(rename = "newText")]
    new_text: String,
}

/// The **applied change** of a mutation, as one card entry per hunk (each side carrying
/// [`DIFF_CONTEXT`] lines of context), or `None` when there is nothing to show.
///
/// This is result **metadata**, never model input: the tool's text stays the one sentence it always
/// was, and this is what the browser renders so a reader sees which lines changed instead of the
/// whole file. `before` is `None` for a file that did not exist (a create draws only its added
/// side).
fn applied_diffs(path: &str, before: Option<&str>, after: &str) -> Option<serde_json::Value> {
    let before = before.unwrap_or("");
    if before == after {
        return None;
    }
    let diff = similar::TextDiff::from_lines(before, after);
    let mut hunks: Vec<AppliedDiff> = Vec::new();
    for group in diff.grouped_ops(DIFF_CONTEXT) {
        let mut old = String::new();
        let mut new = String::new();
        for op in &group {
            for change in diff.iter_changes(op) {
                match change.tag() {
                    similar::ChangeTag::Delete => old.push_str(change.value()),
                    similar::ChangeTag::Insert => new.push_str(change.value()),
                    similar::ChangeTag::Equal => {
                        old.push_str(change.value());
                        new.push_str(change.value());
                    }
                }
            }
        }
        // The runner's trailing newline is a terminator, not an extra empty line.
        let old = old.strip_suffix('\n').unwrap_or(&old).to_string();
        let new = new.strip_suffix('\n').unwrap_or(&new).to_string();
        hunks.push(AppliedDiff {
            path: path.to_string(),
            old_text: if old.is_empty() { None } else { Some(old) },
            new_text: new,
        });
    }
    if hunks.is_empty() {
        return None;
    }
    let size: usize = hunks
        .iter()
        .map(|hunk| hunk.old_text.as_deref().map_or(0, str::len) + hunk.new_text.len())
        .sum();
    if size > DIFF_META_MAX_BYTES {
        harness_log::debug(
            "harness-filesystem-tools",
            format!("'{path}': the applied diff is {size} bytes; reporting the change without it"),
        );
        return None;
    }
    Some(serde_json::json!({ "diffs": hunks }))
}

/// Read a file's text for the diff basis: `None` when it is not there (a create) or not readable as
/// UTF-8 (the mutation itself will report why).
fn diff_basis(full_path: &Path) -> Option<String> {
    std::fs::read_to_string(full_path).ok()
}

/// Count non-overlapping occurrences of `needle` in `haystack`.
fn count_matches(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack.match_indices(needle).count()
}

// --- Tool builders -----------------------------------------------------------

fn tool(name: &str, description: Option<String>, parameters: serde_json::Value) -> ToolBuilder {
    Tool::builder(name, description, parameters).options(ToolOptions { parallel: true, ..Default::default() })
}

fn str_arg<'a>(args: &'a serde_json::Value, tool: &str, key: &str) -> Result<&'a str, ToolError> {
    args.get(key).and_then(|v| v.as_str()).ok_or_else(|| ToolError::new(tool, format!("missing required string argument \"{key}\"")))
}

/// The key the schemas declare for a **file**.
pub const FILE_PATH_ARG: &str = "file_path";
/// The key the schemas declare for a **directory** (and the family's alias for a file).
pub const PATH_ARG: &str = "path";

/// A path argument, looked up under its canonical key and under the family's alias for it.
///
/// The schemas name a file `file_path` — the key models reach for first, and the one
/// `read`/`write`/`edit`/`read_image` have always declared — and a directory `path` (`glob` and
/// `grep`'s search base). Models do not always respect the distinction: one that has learned
/// `file_path` sends it to `str_replace_editor`, whose schema used to say `path`, and the call
/// died with `missing required string argument "path"` — a dead end, because the schema in front
/// of the model was the one it had already ignored. Every tool therefore accepts *both*, while
/// its schema and its error keep naming the canonical one.
///
/// A blank value counts as absent, so `""` cannot resolve to the workspace root and fail
/// somewhere far less informative than here.
fn path_value<'a>(args: &'a serde_json::Value, canonical: &str, alias: &str) -> Option<&'a str> {
    let value = |key: &str| args.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|text| !text.is_empty());
    value(canonical).or_else(|| value(alias))
}

/// The **file-contents** argument.
pub const CONTENT_ARG: &str = "content";
/// The name `str_replace_editor`'s `create` gives that same argument.
pub const FILE_TEXT_ARG: &str = "file_text";

/// The **old-text** argument, as `edit` declares it.
pub const OLD_STRING_ARG: &str = "old_string";
/// The name `str_replace_editor`'s `str_replace` gives that same argument.
pub const OLD_STR_ARG: &str = "old_str";

/// The **replacement-text** argument, as `edit` declares it.
pub const NEW_STRING_ARG: &str = "new_string";
/// The name `str_replace_editor` gives that same argument (`str_replace` and `insert`).
pub const NEW_STR_ARG: &str = "new_str";

/// A string argument looked up under its canonical key and the family's alias for it.
///
/// The same trap as [`path_arg`], one argument over: `write` names the file's contents
/// `content`, while `str_replace_editor`'s `create` names the *identical* thing `file_text`.
/// Both schemas are in front of the model at once, so it mixes them up — and the failure is a
/// dead end, because the schema it read belongs to the other tool. A call that used the other
/// name is understood, while the schema and the error keep naming the canonical one.
///
/// The replacement pair splits the same way: `edit` declares `old_string`/`new_string`, while
/// `str_replace_editor` declares `old_str`/`new_str` (`new_str` also serves `insert`) for the
/// identical thing. Whichever tool's spelling a call arrives with is understood.
///
/// Unlike a path, an **empty value is present**: writing an empty file is legitimate, so only a
/// genuinely absent key is an error.
fn str_arg_alias(args: &serde_json::Value, tool: &str, canonical: &str, alias: &str) -> Result<String, ToolError> {
    let value = |key: &str| args.get(key).and_then(|v| v.as_str());
    if let Some(text) = value(canonical) {
        return Ok(text.to_string());
    }
    if let Some(text) = value(alias) {
        harness_log::debug(
            "harness-filesystem-tools",
            format!("tool '{tool}' was called with the alias '{alias}' for '{canonical}'; accepted"),
        );
        return Ok(text.to_string());
    }
    Err(ToolError::new(tool, format!("missing required string argument \"{canonical}\"")))
}

/// The required path argument: the canonical key, or its alias (spec: the model may name it
/// either way), or an error naming the canonical one.
fn path_arg(args: &serde_json::Value, tool: &str, canonical: &str, alias: &str) -> Result<String, ToolError> {
    match path_value(args, canonical, alias) {
        Some(text) => {
            if args.get(canonical).and_then(|v| v.as_str()).map(str::trim).filter(|text| !text.is_empty()).is_none() {
                harness_log::debug(
                    "harness-filesystem-tools",
                    format!("tool '{tool}' was called with the alias '{alias}' for '{canonical}'; accepted"),
                );
            }
            Ok(text.to_string())
        }
        None => Err(ToolError::new(tool, format!("missing required string argument \"{canonical}\""))),
    }
}

/// The `read` tool. Resolves the caller's session observation state and records
/// the outcome so subsequent `write`/`edit` calls are properly fenced.
pub fn read_file_tool(file_state: FileSystemState, policy: SharedPathPolicy, private_homes: PrivateHomesResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["file_path"],
        "properties": {
            "file_path": { "type": "string", "description": "Path to read, resolved by the filesystem backend." },
            "offset": { "type": "number", "description": "1-based first line to return. Defaults to 1." },
            "limit": { "type": "number", "description": format!("Maximum number of lines to return, up to {READ_LIMIT}. Defaults to {READ_LIMIT}.") }
        }
    });
    tool(READ_FILE_TOOL_NAME, Some("Read a UTF-8 text file and return line-numbered content.".to_string()), parameters)
        .short_system_prompt("read a file with this tool instead of `cat`, `head`, `tail` or `sed -n`, and read a long one in windows with `offset` and `limit`; the result says which lines it showed and how to continue.")
        .handler(Arc::new(move |ctx, args| {
            let file_state = file_state.clone();
            let policy = policy.clone();
            let private_homes = private_homes.clone();
            Box::pin(async move {
                let base = workspace_base(&ctx)?;
                // The sandbox's home rule is a property of the caller's workspace, so the policy is
                // resolved per call rather than captured once (`specs/full-access-specs.md` §2.8).
                let policy = session_policy(&policy, &private_homes, ctx.caller.session_id.as_deref().unwrap_or_default());
                let path_value = path_arg(&args, READ_FILE_TOOL_NAME, FILE_PATH_ARG, PATH_ARG)?;
                let offset = line_window_arg(&args, "offset")?;
                let limit = line_window_arg(&args, "limit")?;
                ensure_access(&policy, &base, &base.join(&path_value), PathAccess::Read, READ_FILE_TOOL_NAME)?;
                if ctx.is_cancelled() {
                    harness_log::warn("harness-filesystem-tools", format!("'{path_value}' cancelled"));
                    return Err(ToolError::cancelled(&ctx.tool_name));
                }
                let state = file_state.state_for(ctx.caller.session_id.as_deref().unwrap_or_default());
                let outcome = run_read_file(&base, &path_value, offset, limit);
                // Record the observation: Present(v) on success, Absent when missing.
                let version = current_version(&base, &path_value);
                if let Some(observation) = read_observation(&outcome, version) {
                    state.record(&base, &path_value, observation);
                }
                outcome
            })
        }))
}

/// Map a `read` outcome to the observation it should record. `None` means the
/// observation state is left untouched (e.g. a read that failed for a reason other
/// than the file missing — a directory, a permission error, oversized content).
fn read_observation(outcome: &harness_tools::ToolResult, version: Option<FsVersion>) -> Option<Observation> {
    match (outcome, version) {
        (Ok(_), Some(v)) => Some(Observation::Present(v)),
        (Err(_), None) => Some(Observation::Absent),
        _ => None,
    }
}

/// Parse one of `read`'s window arguments (`offset`, `limit`).
///
/// Absent (or explicitly `null`) means "not given". Anything present must be a positive integer:
/// a fractional number, a string, zero or a negative value is the caller's mistake and is named as
/// such rather than silently defaulted, because a window the caller did not ask for is how a model
/// ends up editing text it never saw.
fn line_window_arg(args: &serde_json::Value, name: &str) -> Result<Option<usize>, ToolError> {
    let Some(value) = args.get(name) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    match value.as_u64() {
        Some(number) if number >= 1 => Ok(Some(number.min(usize::MAX as u64) as usize)),
        _ => Err(ToolError::new(READ_FILE_TOOL_NAME, format!("{name} must be a positive integer"))),
    }
}

/// The `write` tool. Enforces the write-intent matrix against the caller's session
/// observation state and commits atomically.
pub fn write_file_tool(file_state: FileSystemState, policy: SharedPathPolicy, private_homes: PrivateHomesResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["file_path", "content"],
        "properties": {
            "file_path": { "type": "string", "description": "Path to write, resolved by the filesystem backend." },
            "content": { "type": "string", "description": "The complete contents to write (the whole file)." }
        }
    });
    tool(
        WRITE_FILE_TOOL_NAME,
        Some("Write text content to a file, creating the directories it needs. To overwrite an existing file, read it first.".to_string()),
        parameters,
    )
        .short_system_prompt("create or replace a whole file with this tool instead of `echo >`, `tee` or a heredoc; it makes the file's directories when they are missing.")
        .handler(Arc::new(move |ctx, args| {
            let file_state = file_state.clone();
            let policy = policy.clone();
            let private_homes = private_homes.clone();
            Box::pin(async move {
                let base = workspace_base(&ctx)?;
                // The sandbox's home rule is a property of the caller's workspace, so the policy is
                // resolved per call rather than captured once (`specs/full-access-specs.md` §2.8).
                let policy = session_policy(&policy, &private_homes, ctx.caller.session_id.as_deref().unwrap_or_default());
                let path_value = path_arg(&args, WRITE_FILE_TOOL_NAME, FILE_PATH_ARG, PATH_ARG)?;
                let content = str_arg_alias(&args, WRITE_FILE_TOOL_NAME, CONTENT_ARG, FILE_TEXT_ARG)?;
                ensure_access(&policy, &base, &base.join(&path_value), PathAccess::Write, WRITE_FILE_TOOL_NAME)?;
                if ctx.is_cancelled() {
                    harness_log::warn("harness-filesystem-tools", format!("'{path_value}' cancelled"));
                    return Err(ToolError::cancelled(&ctx.tool_name));
                }
                // A write is how a project's layout is created, so the file's directories are made
                // when they are missing — under the same policy, and only after each step has been
                // proven to stay inside the workspace (see `create_parent_dirs`).
                ensure_write_directory(&policy, &base, &base.join(&path_value), WRITE_FILE_TOOL_NAME)?;
                let state = file_state.state_for(ctx.caller.session_id.as_deref().unwrap_or_default());
                // The diff basis is read *before* the write: the applied change is what the browser
                // draws, and `None` means "there was no file", which the card shows as a create.
                let basis = diff_basis(&base.join(&path_value));
                let out = run_write_file(&base, &path_value, &content, &state)?;
                if let Some(meta) = applied_diffs(&path_value, basis.as_deref(), &content) {
                    ctx.set_meta(meta);
                }
                Ok(out)
            })
        }))
}

/// The `edit` tool. Replaces `old_string` with `new_string` under the edit guard.
pub fn edit_file_tool(file_state: FileSystemState, policy: SharedPathPolicy, private_homes: PrivateHomesResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["file_path", "old_string", "new_string"],
        "properties": {
            "file_path": { "type": "string", "description": "Path to edit, resolved by the filesystem backend." },
            "old_string": { "type": "string", "description": "Exact text to replace." },
            "new_string": { "type": "string", "description": "Replacement text." },
            "replace_all": { "type": "boolean", "description": "When true, replaces all occurrences. When false (default), old_string must match uniquely." }
        }
    });
    tool(EDIT_FILE_TOOL_NAME, Some("Replace occurrences of old_string with new_string in a file. The file must have been read first.".to_string()), parameters)
        .short_system_prompt("change part of a file with this tool instead of `sed -i`, `awk` or `perl -pi`.")
        .handler(Arc::new(move |ctx, args| {
            let file_state = file_state.clone();
            let policy = policy.clone();
            let private_homes = private_homes.clone();
            Box::pin(async move {
                let base = workspace_base(&ctx)?;
                // The sandbox's home rule is a property of the caller's workspace, so the policy is
                // resolved per call rather than captured once (`specs/full-access-specs.md` §2.8).
                let policy = session_policy(&policy, &private_homes, ctx.caller.session_id.as_deref().unwrap_or_default());
                let path_value = path_arg(&args, EDIT_FILE_TOOL_NAME, FILE_PATH_ARG, PATH_ARG)?;
                let old = str_arg_alias(&args, EDIT_FILE_TOOL_NAME, OLD_STRING_ARG, OLD_STR_ARG)?;
                let new = str_arg_alias(&args, EDIT_FILE_TOOL_NAME, NEW_STRING_ARG, NEW_STR_ARG)?;
                let replace_all = args.get("replace_all").and_then(|v| v.as_bool()).unwrap_or(false);
                ensure_access(&policy, &base, &base.join(&path_value), PathAccess::Write, EDIT_FILE_TOOL_NAME)?;
                if ctx.is_cancelled() {
                    harness_log::warn("harness-filesystem-tools", format!("'{path_value}' cancelled"));
                    return Err(ToolError::cancelled(&ctx.tool_name));
                }
                let state = file_state.state_for(ctx.caller.session_id.as_deref().unwrap_or_default());
                let basis = diff_basis(&base.join(&path_value));
                let out = run_edit_file(&base, &path_value, &old, &new, replace_all, &state)?;
                // The card the browser draws is the *applied* change (every occurrence for
                // `replace_all`), with context lines from the file itself.
                if let Some(before) = basis.as_deref() {
                    if let Some(after) = diff_basis(&base.join(&path_value)) {
                        if let Some(meta) = applied_diffs(&path_value, Some(before), &after) {
                            ctx.set_meta(meta);
                        }
                    }
                }
                Ok(out)
            })
        }))
}

// --- Unified editor: str_replace_editor ------------------------------------
//
// `str_replace_editor` is a single-tool replacement for models trained on the
// Anthropic-style editing schema (spec §3.7). It wraps the same read/write/edit
// machinery already above — `create` reuses the write-intent matrix,
// `str_replace` reuses the unique-match `edit` guard, `insert` reuses the
// observation + version guard — and `view` renders line-numbered text. Like
// `write`/`edit`, it is gated by the session observation policy.

/// Parse the optional `view_range` argument into a 1-based inclusive `(start, end)`.
/// Returns `None` when the argument is absent or is not an array of exactly two
/// integers.
fn parse_view_range(args: &serde_json::Value) -> Option<(i64, i64)> {
    let arr = args.get("view_range")?.as_array()?;
    if arr.len() != 2 {
        return None;
    }
    let start = arr[0].as_i64()?;
    let end = arr[1].as_i64()?;
    Some((start, end))
}

/// Parse a required integer argument.
fn int_arg(args: &serde_json::Value, tool: &str, key: &str) -> Result<i64, ToolError> {
    args.get(key).and_then(|v| v.as_i64()).ok_or_else(|| ToolError::new(tool, format!("missing required integer argument \"{key}\"")))
}

/// Render file contents as line-numbered text (`cat -n` style), optionally limiting
/// the output to a 1-based inclusive `[start, end]` range.
fn format_view_line_numbers(_path: &str, contents: &str, view_range: &Option<(usize, usize)>) -> String {
    let lines: Vec<&str> = contents.split_inclusive('\n').collect();
    let start = view_range.map(|(s, _)| s).unwrap_or(1);
    let end = view_range.map(|(_, e)| e);
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let lineno = idx + 1;
        if lineno < start {
            continue;
        }
        if let Some(e) = end && lineno > e {
            break;
        }
        out.push_str(&format!("{lineno:>3}\t{line}"));
    }
    out
}

/// Recursively list non-hidden file entries up to `max_depth` levels below `dir`,
/// each on its own line, prefixed with the directory header.
fn list_directory_contents(dir: &Path, max_depth: usize) -> String {
    let mut out = String::new();
    out.push_str(&format!("Directory contents for {}:\n", dir.display()));
    collect_dir_entries(dir, max_depth, &mut out);
    out
}

fn collect_dir_entries(dir: &Path, depth: usize, out: &mut String) {
    if depth == 0 {
        return;
    }
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            entries.push(entry.path());
        }
    }
    entries.sort();
    for path in entries {
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            collect_dir_entries(&path, depth - 1, out);
        } else {
            out.push_str(&format!("{}\n", path.display()));
        }
    }
}

/// `view` on a file or directory. A directory is listed non-recursively to two
/// levels of depth; a file is rendered line-numbered (optionally within a range).
/// The `str_replace_editor`'s `view` command.
fn run_str_replace_editor_view(base: &Path, path: &str, view_range: &Option<(usize, usize)>) -> harness_tools::ToolResult {
    let full_path = base.join(path);
    let meta = match std::fs::metadata(&full_path) {
        Ok(m) => m,
        Err(err) => {
            let kind = if err.kind() == std::io::ErrorKind::NotFound { "No such file" } else { "Cannot access" };
            return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("{kind} '{path}': {err}")));
        }
    };
    if meta.is_dir() {
        return Ok(clip_view(list_directory_contents(&full_path, 2)));
    }
    let bytes = match std::fs::read(&full_path) {
        Ok(b) => b,
        Err(err) => return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("could not read '{path}': {err}"))),
    };
    match String::from_utf8(bytes) {
        Ok(contents) => Ok(clip_view(format_view_line_numbers(path, &contents, view_range))),
        Err(_) => Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("'{path}' could not be read as UTF-8"))),
    }
}

/// Maximum characters one `view` returns before it is clipped.
///
/// The command reads **any** part of a file the caller names (`view_range`), so this is a bound on
/// what one answer shows, not on what can be read: without it a `view` of a large file poured the
/// whole thing into the conversation — into the browser's row and into the next request — which is
/// the shape the `read` window exists to avoid. A clip says so, and says what to do instead.
const VIEW_MAX_CHARS: usize = 16_000;

/// Clip a `view` answer to [`VIEW_MAX_CHARS`], naming the way to see the rest.
fn clip_view(text: String) -> String {
    if text.chars().count() <= VIEW_MAX_CHARS {
        return text;
    }
    let head: String = text.chars().take(VIEW_MAX_CHARS).collect();
    format!("{head}\n[... view clipped at {VIEW_MAX_CHARS} characters; pass view_range to read a narrower range ...]\n")
}

/// `create`: fail if the file already exists; otherwise write `file_text`. Reuses the
/// write-intent matrix (createIfAbsent) via [`run_write_file`], which refuses to
/// overwrite a file the agent has not observed.
fn run_str_replace_editor_create(base: &Path, path: &str, file_text: &str, state: &ObservedState) -> harness_tools::ToolResult {
    if std::fs::metadata(base.join(path)).is_ok() {
        return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("create failed: '{path}' already exists")));
    }
    run_write_file(base, path, file_text, state)
}

/// `str_replace`: replace a uniquely-matched `old_str` with `new_str`. Reuses the
/// `edit` guard (observe-present + version + unique match).
fn run_str_replace_editor_str_replace(base: &Path, path: &str, old_str: &str, new_str: &str, state: &ObservedState) -> harness_tools::ToolResult {
    run_edit_file(base, path, old_str, new_str, false, state)
}

/// `insert`: insert `new_str` after line `insert_line` (0-based: 0 = start of file).
/// Reuses the same observe-present + version guard as `edit`.
fn run_str_replace_editor_insert(base: &Path, path: &str, new_str: &str, insert_line: i64, state: &ObservedState) -> harness_tools::ToolResult {
    match state.observation(base, path) {
        Observation::Unseen => return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("insert requires reading '{path}' first"))),
        Observation::Absent => return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("cannot insert into '{path}': not found"))),
        Observation::Present(version) => {
            let disk = current_version(base, path).ok_or_else(|| ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("cannot insert into '{path}': file disappeared from disk while reading")))?;
            if disk != version {
                return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("cannot insert into '{path}': file has been modified since it was read; re-read the file")));
            }
        }
    }

    let full_path = base.join(path);
    let contents = std::fs::read_to_string(&full_path).map_err(|e| ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("could not read '{path}': {e}")))?;
    let lines: Vec<&str> = contents.split_inclusive('\n').collect();
    let n = lines.len();

    if insert_line < 0 {
        return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, "insert_line must be >= 0".to_string()));
    }
    if insert_line as usize > n {
        return Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("insert_line {insert_line} is out of range (0..={n})")));
    }
    let insert_at = insert_line as usize;

    let before: String = lines[0..insert_at].join("");
    let after: String = lines[insert_at..].join("");

    let mut out = String::new();
    out.push_str(&before);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(new_str);
    if !new_str.ends_with('\n') && !after.is_empty() && !after.starts_with('\n') {
        out.push('\n');
    }
    out.push_str(&after);

    atomic_write(STR_REPLACE_EDITOR_TOOL_NAME, &full_path, &out)?;
    if let Some(v) = current_version(base, path) {
        state.record(base, path, Observation::Present(v));
    }
    Ok(format!("Insert OK: new content inserted into '{path}'."))
}

/// Dispatch a single `str_replace_editor` call to the matching command handler,
/// validating the arguments each command requires.
fn run_str_replace_editor(base: &Path, path: &str, command: &str, args: &serde_json::Value, state: &ObservedState) -> harness_tools::ToolResult {
    match command {
        "view" => {
            // `view_range` is optional: absent means "show the whole file", a present
            // but malformed value is a hard error.
            let range = match args.get("view_range") {
                None => None,
                Some(_) => Some(parse_view_range(args)
                    .map(|(s, e)| (s as usize, e as usize))
                    .ok_or_else(|| ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, "view_range must be an array of exactly two integers"))?),
            };
            run_str_replace_editor_view(base, path, &range)
        }
        "create" => {
            let file_text = str_arg_alias(args, STR_REPLACE_EDITOR_TOOL_NAME, FILE_TEXT_ARG, CONTENT_ARG)?;
            run_str_replace_editor_create(base, path, &file_text, state)
        }
        "str_replace" => {
            let old_str = str_arg_alias(args, STR_REPLACE_EDITOR_TOOL_NAME, OLD_STR_ARG, OLD_STRING_ARG)?;
            let new_str = str_arg_alias(args, STR_REPLACE_EDITOR_TOOL_NAME, NEW_STR_ARG, NEW_STRING_ARG)?;
            run_str_replace_editor_str_replace(base, path, &old_str, &new_str, state)
        }
        "insert" => {
            let new_str = str_arg_alias(args, STR_REPLACE_EDITOR_TOOL_NAME, NEW_STR_ARG, NEW_STRING_ARG)?;
            let insert_line = int_arg(args, STR_REPLACE_EDITOR_TOOL_NAME, "insert_line")?;
            run_str_replace_editor_insert(base, path, &new_str, insert_line, state)
        }
        other => Err(ToolError::new(STR_REPLACE_EDITOR_TOOL_NAME, format!("unknown command '{other}'"))),
    }
}

/// The `str_replace_editor` tool. One tool for view / create / str_replace / insert,
/// gated by the caller's session observation policy.
pub fn str_replace_editor_tool(file_state: FileSystemState, policy: SharedPathPolicy, private_homes: PrivateHomesResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["command", "file_path"],
        "properties": {
            "command": { "type": "string", "enum": ["view", "create", "str_replace", "insert"], "description": "The command to run." },
            "file_path": { "type": "string", "description": "Path to the file (or to a directory, for `view`), resolved by the filesystem backend." },
            "file_text": { "type": "string", "description": "Required for create: the file's contents (the same text `write` takes as `content`; create makes missing directories too)." },
            "old_str": { "type": "string", "description": "Required for str_replace: exact string to be replaced." },
            "new_str": { "type": "string", "description": "Required for str_replace and insert: replacement or inserted text." },
            "insert_line": { "type": "integer", "description": "Required for insert: 0-based line number after which new_str is inserted." },
            "view_range": { "type": "array", "items": { "type": "integer" }, "description": "Optional for view: [start_line, end_line] 1-based range." }
        }
    });
    tool(STR_REPLACE_EDITOR_TOOL_NAME, Some("Custom editing tool for viewing, creating and editing files.".to_string()), parameters)
        // Two tools can edit a file: say which one to reach for, instead of leaving the
        // model to guess between `edit` and this.
        .short_system_prompt("prefer `read`/`write`/`edit` for ordinary file work; use this only to view a line range or insert at a line.")
        .handler(Arc::new(move |ctx, args| {
            let file_state = file_state.clone();
            let policy = policy.clone();
            let private_homes = private_homes.clone();
            Box::pin(async move {
                let base = workspace_base(&ctx)?;
                // The sandbox's home rule is a property of the caller's workspace, so the policy is
                // resolved per call rather than captured once (`specs/full-access-specs.md` §2.8).
                let policy = session_policy(&policy, &private_homes, ctx.caller.session_id.as_deref().unwrap_or_default());
                let command = str_arg(&args, STR_REPLACE_EDITOR_TOOL_NAME, "command")?.to_string();
                let path = path_arg(&args, STR_REPLACE_EDITOR_TOOL_NAME, FILE_PATH_ARG, PATH_ARG)?;
                // `view` only reads; every other command mutates the path.
                let access = if command == "view" { PathAccess::Read } else { PathAccess::Write };
                ensure_access(&policy, &base, &base.join(&path), access, STR_REPLACE_EDITOR_TOOL_NAME)?;
                if ctx.is_cancelled() {
                    harness_log::warn("harness-filesystem-tools", format!("str_replace_editor '{command}' on '{path}' cancelled"));
                    return Err(ToolError::cancelled(&ctx.tool_name));
                }
                if command == "create" {
                    // `create` is `write` under another name, so it creates the file's directories
                    // the same way — and under the same checks.
                    ensure_write_directory(&policy, &base, &base.join(&path), STR_REPLACE_EDITOR_TOOL_NAME)?;
                }
                let state = file_state.state_for(ctx.caller.session_id.as_deref().unwrap_or_default());
                run_str_replace_editor(&base, &path, &command, &args, &state)
            })
        }))
}

// --- Image reading: read_image ---------------------------------------------
//
// `read_image` returns visual multimodal content for an image (spec §3.4). Like the
// discovery tools it is read-only and takes no [`FileSystemState`]; instead it is
// gated by a [`ModelCapabilityResolver`] that answers, per session, whether the
// model route declares vision input. The capability is checked *before* any bytes
// are read, so an unsupported route never sees file contents. `read_image` is a
// sibling of `read` and lives in the same `read-only` sandbox as the discovery tools.

/// Maximum bytes `read_image` will accept (the spec's image byte ceiling). Files
/// larger than this are rejected rather than streamed into the model's context.
const MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;

/// A supported image container format, identified by its leading magic bytes
/// (spec §3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
}

/// Detect a supported image format from its leading magic bytes. Returns `None` when
/// the bytes are too short or match none of PNG / JPEG / GIF / WebP.
fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else {
        None
    }
}

fn format_tag(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Gif => "gif",
        ImageFormat::Webp => "webp",
    }
}

/// A resolver the `read_image` tool captures to check whether a session's model route
/// declares vision input capability (spec §3.4), keyed by `session_id`. Mirrors
/// `harness-goals`' [`harness_goals::GoalSystemResolver`] and this crate's
/// [`FileSystemStateResolver`]: the orchestrator builds it once (it owns the
/// model-route configuration) and every handler clones the same cheap `Arc` handle.
/// Resolving `false` means the route did not declare vision, so `read_image` is
/// refused before any bytes are read.
pub type ModelCapabilityResolver = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Read `path`, verify it is a supported image within the byte ceiling, and return a
/// structured visual-attachment block (spec §3.4). Pure (no session state), so it is
/// unit-tested without a running model.
fn run_read_image(base: &Path, path: &str) -> harness_tools::ToolResult {
    if path.trim().is_empty() {
        return Err(ToolError::new(READ_IMAGE_TOOL_NAME, "missing required argument \"file_path\""));
    }
    let full_path = base.join(path);
    let bytes = match std::fs::read(&full_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::new(READ_IMAGE_TOOL_NAME, format!("No such file '{path}'")));
        }
        Err(err) => return Err(ToolError::new(READ_IMAGE_TOOL_NAME, format!("could not read '{path}': {err}"))),
    };
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ToolError::new(
            READ_IMAGE_TOOL_NAME,
            format!("'{path}' is too large ({} bytes); it exceeds the image limit", bytes.len()),
        ));
    }
    let format = detect_image_format(&bytes).ok_or_else(|| {
        ToolError::new(READ_IMAGE_TOOL_NAME, format!("'{path}' is not a supported image (expected PNG, JPEG, GIF, or WebP)"))
    })?;
    Ok(structured_attachment(path, format))
}

/// The structured visual-attachment block returned for a valid image (spec §3.4): a
/// JSON object describing the attachment type, its source, and the detected format.
fn structured_attachment(path: &str, format: ImageFormat) -> String {
    serde_json::json!({
        "type": "image",
        "source": { "type": "file_path", "file_path": path },
        "format": format_tag(format),
    }).to_string()
}

/// The `read_image` tool. Reads an image and returns a structured visual-attachment
/// block (spec §3.4), but only when the caller's session model route declares vision
/// input capability — enforced by the captured [`ModelCapabilityResolver`] *before*
/// any bytes are read. It is read-only (like `glob`/`grep`), so it takes only a
/// capability resolver and a `root` — no [`FileSystemState`].
pub fn read_image_tool(capability: ModelCapabilityResolver, policy: SharedPathPolicy, private_homes: PrivateHomesResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["file_path"],
        "properties": {
            "file_path": { "type": "string", "description": "Path to the image file (PNG, JPEG, WebP, or GIF)." }
        }
    });
    tool(READ_IMAGE_TOOL_NAME, Some("Read an image file and return its visual content.".to_string()), parameters)
        .short_system_prompt("read an image with this tool instead of inspecting its bytes through the shell.")
        .handler(Arc::new(move |ctx, args| {
            let capability = capability.clone();
            let policy = policy.clone();
            let private_homes = private_homes.clone();
            Box::pin(async move {
                let base = workspace_base(&ctx)?;
                // The sandbox's home rule is a property of the caller's workspace, so the policy is
                // resolved per call rather than captured once (`specs/full-access-specs.md` §2.8).
                let policy = session_policy(&policy, &private_homes, ctx.caller.session_id.as_deref().unwrap_or_default());
                let path = path_arg(&args, READ_IMAGE_TOOL_NAME, FILE_PATH_ARG, PATH_ARG)?;
                ensure_access(&policy, &base, &base.join(&path), PathAccess::Read, READ_IMAGE_TOOL_NAME)?;
                if ctx.is_cancelled() {
                    harness_log::warn("harness-filesystem-tools", format!("read_image '{path}' cancelled"));
                    return Err(ToolError::cancelled(&ctx.tool_name));
                }
                let session_id = ctx.caller.session_id.as_deref().unwrap_or_default();
                if !capability(session_id) {
                    return Err(ToolError::new(READ_IMAGE_TOOL_NAME, "current model route does not declare vision input capability"));
                }
                run_read_image(&base, &path)
            })
        }))
}

// --- Filesystem discovery: glob + grep --------------------------------------
//
// `glob` and `grep` are read-only discovery tools (spec: Part I "Discovery &
// Search"). They sit under the same `read-only` sandbox as `read` and never mutate
// the observed state, so they take only a `root` — no `FileSystemState`. Both are
// ripgrep-backed (spec architecture): `run_*` spawns `rg` and parses its stdout
// through pure helpers (`sort_by_modified_desc`, `render_grep`) that are unit
// tested without a running model.

/// True when any path component is a version-control metadata directory, which glob
/// must never surface.
fn excludes_vcs_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(s) if s == ".git" || s == ".svn" || s == ".hg"))
}

/// Run `rg` once under `base`, capturing stdout + stderr. Returns the exit code
/// (or -1 if the process was killed), the decoded stdout, and the decoded stderr.
fn run_rg(base: &Path, args: &[&str]) -> Result<(i32, String, String), std::io::Error> {
    let output = Command::new("rg").args(args).current_dir(base).output()?;
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((code, stdout, stderr))
}

/// What a discovery tool's `path` argument points at.
///
/// Both tools run ripgrep with the search base as its **working directory**, so the results come
/// back relative to what the model asked for. That made a *file* base fail with the OS's own
/// `Not a directory (os error 20)` — an error the model can do nothing with, on a path `grep`
/// documents as "file or directory". A file is resolved to its parent plus its name instead: `rg`
/// searches an explicit file target, so grepping one file is exactly what the caller meant.
enum SearchBase {
    /// A directory: ripgrep walks it in place.
    Directory(PathBuf),
    /// One file: ripgrep runs in its parent, pointed at its name.
    File { parent: PathBuf, name: String },
}

/// Resolve a discovery tool's search base, or explain — in the tool's own words — why it cannot be
/// searched. A missing path is reported here rather than as a spawn failure.
fn resolve_search_base(tool: &str, base: &Path) -> Result<SearchBase, ToolError> {
    match std::fs::metadata(base) {
        Ok(meta) if meta.is_dir() => Ok(SearchBase::Directory(base.to_path_buf())),
        Ok(_) => {
            let parent = base.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            match base.file_name() {
                Some(name) => Ok(SearchBase::File { parent: parent.to_path_buf(), name: name.to_string_lossy().into_owned() }),
                None => Err(ToolError::new(tool, format!("cannot search '{}': it is not a regular file", base.display()))),
            }
        }
        Err(err) => Err(ToolError::new(tool, format!("cannot search '{}': {err}", base.display()))),
    }
}

/// A file's (mtime) ordering key. Higher seconds / nanoseconds sort first; equal times
/// fall back to ascending path so the ordering is stable and deterministic.
struct MtimeKey {
    sec: i64,
    nsec: u32,
    path: String,
}

/// Comparator used by `sort_by_modified_desc`: most-recently modified first, ties broken
/// by path ascending. Kept as a pure function so the ordering (including ties) is unit
/// testable without touching the filesystem.
fn mtime_key_order(a: &MtimeKey, b: &MtimeKey) -> std::cmp::Ordering {
    b.sec.cmp(&a.sec).then(b.nsec.cmp(&a.nsec)).then_with(|| a.path.cmp(&b.path))
}

/// Order `files` by modification time, most-recent first (ties break by path). Files that
/// can no longer be stat-ed sort last.
fn sort_by_modified_desc(base: &Path, files: &[PathBuf]) -> Vec<PathBuf> {
    let mut keys: Vec<MtimeKey> = files
        .iter()
        .map(|f| match std::fs::metadata(base.join(f)) {
            Ok(m) => MtimeKey { sec: m.mtime(), nsec: m.mtime_nsec() as u32, path: f.to_string_lossy().into_owned() },
            Err(_) => MtimeKey { sec: i64::MIN, nsec: 0, path: f.to_string_lossy().into_owned() },
        })
        .collect();
    keys.sort_by(mtime_key_order);
    keys.into_iter().map(|k| PathBuf::from(k.path)).collect()
}

/// Execute a `glob` search under `base` for `pattern`. Returns newline-separated
/// relative paths, most-recently modified first, capped at `GLOB_MAX_RESULTS`;
/// VCS-contained paths are dropped. rg exits 0 (found) / 1 (no matches) / 2 (error).
fn run_glob(base: &Path, pattern: &str) -> harness_tools::ToolResult {
    // `glob` walks a tree, so a file base is a mistake worth naming rather than an `os error 20`.
    let dir = match resolve_search_base(GLOB_TOOL_NAME, base)? {
        SearchBase::Directory(dir) => dir,
        SearchBase::File { .. } => {
            return Err(ToolError::new(
                GLOB_TOOL_NAME,
                format!("cannot glob '{}': it is a file, not a directory; pass the directory to search", base.display()),
            ))
        }
    };
    let (code, stdout, stderr) = match run_rg(&dir, &["--files", "--no-messages", "--glob", pattern]) {
        Ok(v) => v,
        Err(e) => return Err(ToolError::new(GLOB_TOOL_NAME, format!("could not run glob: {e}"))),
    };
    if code != 0 && code != 1 {
        return Err(ToolError::new(GLOB_TOOL_NAME, format!("rg failed: {stderr}")));
    }
    let files: Vec<PathBuf> = stdout.lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect();
    let filtered: Vec<PathBuf> = files.into_iter().filter(|f| !excludes_vcs_component(f)).collect();
    let sorted = sort_by_modified_desc(&dir, &filtered);
    let matched: Vec<String> = sorted.into_iter().take(GLOB_MAX_RESULTS).map(|p| p.to_string_lossy().into_owned()).collect();
    if matched.is_empty() {
        Ok("(no matches.)".to_string())
    } else {
        Ok(matched.join("\n"))
    }
}

/// Truncate a line to `max` bytes on a UTF-8 char boundary, with the spec's suffix.
fn truncate_line_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... (line truncated to {max} chars)", &s[..end])
}

/// Parse ripgrep's `--no-heading --line-number` stdout (`path:line:content`) into the
/// spec's grouped rendering. Groups by path in first-appearance order, caps matches at
/// `GREP_MAX_MATCHES`, and truncates each line's content to `GREP_MAX_LINE_BYTES`.
fn render_grep(raw: &str) -> String {
    struct Match {
        path: String,
        line: usize,
        content: String,
    }
    let mut matches: Vec<Match> = Vec::new();
    for line in raw.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, ':');
        let path = parts.next().unwrap_or("");
        let line_no = parts.next().and_then(|l| l.trim().parse::<usize>().ok()).unwrap_or(0);
        let content = parts.next().unwrap_or("");
        matches.push(Match { path: path.to_string(), line: line_no, content: content.to_string() });
    }
    if matches.len() > GREP_MAX_MATCHES {
        matches.truncate(GREP_MAX_MATCHES);
    }
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    for m in &matches {
        if !groups.contains_key(&m.path) {
            order.push(m.path.clone());
        }
        groups.entry(m.path.clone()).or_default().push((m.line, m.content.clone()));
    }
    let mut out = String::new();
    for (i, path) in order.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(path);
        out.push_str(":\n");
        for (line, content) in groups.get(path).expect("group exists") {
            out.push_str(&format!("    {line}: {}\n", truncate_line_bytes(content, GREP_MAX_LINE_BYTES)));
        }
    }
    if out.is_empty() {
        "(no matches.)".to_string()
    } else {
        out
    }
}

/// Execute a `grep` search under `base` for `pattern`. `include`, when non-empty, is
/// passed to rg as an extra `--glob` to filter searched files.
fn run_grep(base: &Path, pattern: &str, include: &str) -> harness_tools::ToolResult {
    // `path` is documented as "file or directory", and a file is a first-class search target for
    // ripgrep: the working directory becomes the file's parent and the file is named explicitly.
    let (cwd, target) = match resolve_search_base(GREP_TOOL_NAME, base)? {
        SearchBase::Directory(dir) => (dir, None),
        SearchBase::File { parent, name } => (parent, Some(name)),
    };
    // `--with-filename`: ripgrep drops the file name when it is given exactly one file to search,
    // and the grouped rendering is built from `path:line:content`.
    let mut args: Vec<&str> = vec!["--no-heading", "--with-filename", "--line-number", "--color", "never", "-e", pattern];
    if !include.is_empty() {
        args.push("--glob");
        args.push(include);
    }
    if let Some(name) = target.as_deref() {
        args.push(name);
    }
    let (code, stdout, stderr) = match run_rg(&cwd, &args) {
        Ok(v) => v,
        Err(e) => return Err(ToolError::new(GREP_TOOL_NAME, format!("could not run grep: {e}"))),
    };
    match code {
        0 => Ok(render_grep(&stdout)),
        1 => Ok("(no matches.)".to_string()),
        _ => {
            if stderr.trim().is_empty() {
                Ok("(no matches.)".to_string())
            } else {
                Err(ToolError::new(GREP_TOOL_NAME, format!("rg failed: {stderr}")))
            }
        }
    }
}

/// Optional string path argument. Returns `.` (resolved against `base`) when absent or
/// empty, so `glob`/`grep` work with just a `pattern`.
fn optional_path_arg(args: &serde_json::Value, canonical: &str, alias: &str) -> PathBuf {
    path_value(args, canonical, alias).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// The `glob` tool. Lists files matching a glob pattern, most-recently modified first.
pub fn glob_tool(policy: SharedPathPolicy, private_homes: PrivateHomesResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["pattern"],
        "properties": {
            "pattern": { "type": "string", "description": "Glob pattern (e.g. \"**/*.txt\", \"src/**/*.json\")." },
            "path": { "type": "string", "description": "Base directory to search in. Defaults to current workspace root." }
        }
    });
    tool(GLOB_TOOL_NAME, Some("Find files matching a glob pattern, sorted by modification time.".to_string()), parameters)
        .short_system_prompt("find files by name with this tool instead of `find`, `ls` or `tree`.")
        .handler(Arc::new(move |ctx, args| {
            let policy = policy.clone();
            let private_homes = private_homes.clone();
            Box::pin(async move {
                let base = workspace_base(&ctx)?;
                // The sandbox's home rule is a property of the caller's workspace, so the policy is
                // resolved per call rather than captured once (`specs/full-access-specs.md` §2.8).
                let policy = session_policy(&policy, &private_homes, ctx.caller.session_id.as_deref().unwrap_or_default());
                let pattern = str_arg(&args, GLOB_TOOL_NAME, "pattern")?.to_string();
                if ctx.is_cancelled() {
                    harness_log::warn("harness-filesystem-tools", format!("glob for '{pattern}' cancelled"));
                    return Err(ToolError::cancelled(&ctx.tool_name));
                }
                let search_base = base.join(&optional_path_arg(&args, PATH_ARG, FILE_PATH_ARG));
                ensure_access(&policy, &base, &search_base, PathAccess::Read, GLOB_TOOL_NAME)?;
                run_glob(&search_base, &pattern)
            })
        }))
}

/// The `grep` tool. Searches file contents with a regular expression, grouped by file.
pub fn grep_tool(policy: SharedPathPolicy, private_homes: PrivateHomesResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["pattern"],
        "properties": {
            "pattern": { "type": "string", "description": "Regular expression pattern to search for." },
            "path": { "type": "string", "description": "File or directory path to search in." },
            "include": { "type": "string", "description": "Glob pattern to filter searched files (e.g. \"*.json\")." }
        }
    });
    tool(GREP_TOOL_NAME, Some("Search file contents using a regular expression.".to_string()), parameters)
        .short_system_prompt("search file contents with this tool instead of `grep` or `rg` in the shell.")
        .handler(Arc::new(move |ctx, args| {
            let policy = policy.clone();
            let private_homes = private_homes.clone();
            Box::pin(async move {
                let base = workspace_base(&ctx)?;
                // The sandbox's home rule is a property of the caller's workspace, so the policy is
                // resolved per call rather than captured once (`specs/full-access-specs.md` §2.8).
                let policy = session_policy(&policy, &private_homes, ctx.caller.session_id.as_deref().unwrap_or_default());
                let pattern = str_arg(&args, GREP_TOOL_NAME, "pattern")?.to_string();
                let include = args.get("include").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if ctx.is_cancelled() {
                    harness_log::warn("harness-filesystem-tools", format!("grep for '{pattern}' cancelled"));
                    return Err(ToolError::cancelled(&ctx.tool_name));
                }
                let search_base = base.join(&optional_path_arg(&args, PATH_ARG, FILE_PATH_ARG));
                ensure_access(&policy, &base, &search_base, PathAccess::Read, GREP_TOOL_NAME)?;
                run_grep(&search_base, &pattern, &include)
            })
        }))
}

/// Build the session-scoped filesystem tool set (`read`, `write`, `edit`,
/// `str_replace_editor`, `read_image`, `glob`, `grep`) over one shared
/// [`FileSystemState`] and one [`ModelCapabilityResolver`] (for `read_image`).
/// `root`, when `Some`, constrains all paths to that directory — the sandbox hook
/// the harness uses. The discovery tools (`glob`, `grep`) and `read_image` are
/// read-only and need no observation state; the mutating/viewing tools share
/// `file_state`. The capability resolver is shared across every `read_image` call.
/// The base directory for a filesystem tool call: the session's **workspace root**,
/// which the harness sets from the workspace's `path` (created through the workspace
/// API). There is no process-global root — a session without a workspace is an error.
fn workspace_base(ctx: &harness_tools::ToolContext) -> Result<PathBuf, ToolError> {
    ctx.caller
        .workspace_root
        .clone()
        .ok_or_else(|| ToolError::new("filesystem", "no workspace is configured for this session; create a workspace through the API"))
}

/// Enforce the operator's path policy for one filesystem tool call.
///
/// This is the in-process twin of the Landlock ruleset the `bash` tools run under: the
/// same [`PathPolicy`] decides, so a path denied to `bash` is denied to `read`/`write`/
/// `edit`/… too (and vice versa). The target is `base.join(path)` and is resolved
/// through symlinks before the decision.
fn ensure_access(
    policy: &PathPolicy,
    workspace: &Path,
    target: &Path,
    access: PathAccess,
    tool: &str,
) -> Result<(), ToolError> {
    policy
        .check_path(workspace, target, access)
        .map_err(|denied| ToolError::new(tool, denied.to_string()))
}

/// The operator's policy as **one call** sees it: the document exactly as written, with the sandbox's
/// own home rule resolved for this caller (`specs/full-access-specs.md` §2.8).
///
/// Everything else — the blocks, the read grants, `allow_list_only` — is the operator's and travels
/// unchanged. This is where the file tools differ between a sandboxed workspace and a full-access one,
/// and it is deliberately one function rather than a branch in each of the seven tools.
fn session_policy(policy: &SharedPathPolicy, private_homes: &PrivateHomesResolver, session_id: &str) -> PathPolicy {
    let mut snapshot = policy_snapshot(policy);
    snapshot.private_homes = private_homes(session_id);
    snapshot
}

/// Create the directories a write target needs, without ever following a link out of the
/// workspace.
///
/// `write` is how an agent lays out a project, so `src/api/routes.rs` has to work when `src/api`
/// does not exist yet. Creating directories is the one place a *new* path component is committed,
/// so every step is checked: an existing component that is a symlink has to resolve inside the
/// workspace (a **dangling** one is refused outright — where it points cannot be proven), a
/// component that is a file is a plain error, and only a genuinely missing component is created.
/// The target itself was already checked against the policy; this is what keeps a link planted
/// *inside* the workspace from moving the write out of it.
///
/// A target outside the workspace (the runtime-state exemption) is left alone: those parents are
/// the system's, and the write itself stays the only thing that touches them.
fn create_parent_dirs(tool: &str, base: &Path, full: &Path) -> Result<(), ToolError> {
    let workspace = harness_sandbox::resolve_existing_prefix(base);
    // The deepest existing prefix canonicalized, the rest appended and `..` already resolved: what
    // is left after the workspace is exactly the part that may still have to be created.
    let resolved = harness_sandbox::resolve_existing_prefix(full);
    let Ok(relative) = resolved.strip_prefix(&workspace) else {
        return Ok(());
    };
    // Everything but the file name itself.
    let Some(dirs) = relative.parent() else {
        return Ok(());
    };
    let mut current = workspace.clone();
    for component in dirs.components() {
        // `..` cannot appear here (`resolve_existing_prefix` normalizes it away); a root or a
        // prefix would not have survived `strip_prefix` above.
        let Component::Normal(name) = component else { continue };
        let next = current.join(name);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::canonicalize(&next).map_err(|err| {
                    ToolError::new(
                        tool,
                        format!(
                            "refusing to write '{}': '{}' is a symbolic link that cannot be resolved ({err})",
                            full.display(),
                            next.display()
                        ),
                    )
                })?;
                if !target.starts_with(&workspace) {
                    return Err(ToolError::new(
                        tool,
                        format!(
                            "refusing to write '{}': '{}' is a symbolic link out of the workspace",
                            full.display(),
                            next.display()
                        ),
                    ));
                }
                current = target;
            }
            Ok(meta) if meta.is_dir() => current = next,
            Ok(_) => {
                return Err(ToolError::new(
                    tool,
                    format!("cannot create '{}': '{}' is not a directory", full.display(), next.display()),
                ))
            }
            Err(_) => {
                std::fs::create_dir(&next).map_err(|err| {
                    ToolError::new(
                        tool,
                        format!("cannot create directory '{}': {err}{hint}", next.display(), hint = write_hint(&err)),
                    )
                })?;
                current = next;
            }
        }
    }
    Ok(())
}

/// Make sure a write target's directory exists, creating what is missing, and re-check the policy
/// once it does.
///
/// The re-check is the belt to the walk's braces: with the directories created the path resolves
/// through symlinks *completely*, so a link that appeared between the first check and this one
/// cannot turn the write into an escape.
fn ensure_write_directory(policy: &PathPolicy, base: &Path, full: &Path, tool: &str) -> Result<(), ToolError> {
    create_parent_dirs(tool, base, full)?;
    policy
        .check_path(base, full, PathAccess::Write)
        .map_err(|denied| ToolError::new(tool, denied.to_string()))
}

/// Build the session-scoped filesystem tool set (`read`, `write`, `edit`,
/// `str_replace_editor`, `read_image`, `glob`, `grep`) over one shared
/// [`FileSystemState`], one [`ModelCapabilityResolver`] (for `read_image`) and the
/// operator's shared [`PathPolicy`].
///
/// Every path argument is checked against the policy before it is touched: the
/// workspace is fully readable/writable, outside reads follow the allow-list rules, and
/// a write outside the workspace is refused. The discovery/read tools need no
/// observation state; the mutating/viewing tools share `file_state`.
pub fn filesystem_tools(
    file_state: FileSystemState,
    capability: ModelCapabilityResolver,
    policy: SharedPathPolicy,
    private_homes: PrivateHomesResolver,
) -> Vec<Tool> {
    vec![
        read_file_tool(file_state.clone(), policy.clone(), private_homes.clone()),
        write_file_tool(file_state.clone(), policy.clone(), private_homes.clone()),
        edit_file_tool(file_state.clone(), policy.clone(), private_homes.clone()),
        str_replace_editor_tool(file_state.clone(), policy.clone(), private_homes.clone()),
        read_image_tool(capability, policy.clone(), private_homes.clone()),
        glob_tool(policy.clone(), private_homes.clone()),
        grep_tool(policy, private_homes),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_tools::CallerContext;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-fs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// The default (permissive) path policy for the tool tests: read outside, write the
    /// workspace. `ensure_access` is exercised with a restrictive policy separately.
    fn test_policy() -> SharedPathPolicy {
        harness_sandbox::shared_policy(harness_sandbox::PathPolicy::new())
    }

    /// The sandbox's built-in home rule, on: what a caller with no resolver gets, and what these tests
    /// (which are about the sandboxed path) mean (`specs/full-access-specs.md` §2.8).
    fn test_homes() -> PrivateHomesResolver {
        Arc::new(|_| true)
    }

    /// The tests that put a **home** in place share this process's environment, so only one may run at
    /// a time: two `HOME`s at once is one test reading the other's fixture.
    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Hold the home environment for one test (poisoning is irrelevant: the lock guards a variable, not
    /// an invariant).
    fn own_the_home() -> std::sync::MutexGuard<'static, ()> {
        HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // --- FsVersion ----------------------------------------------------------

    #[test]
    fn version_changes_when_file_changes() {
        let dir = temp_dir("version");
        let file = dir.join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        let v1 = current_version(&dir, "a.txt").unwrap();
        std::fs::write(&file, "hello world").unwrap();
        let v2 = current_version(&dir, "a.txt").unwrap();
        assert_ne!(v1, v2, "a content change must bump the version token");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- read_observation mapping -------------------------------------------

    #[test]
    fn read_observation_maps_outcomes_correctly() {
        let dir = temp_dir("obs");
        std::fs::write(dir.join("f.txt"), "contents").unwrap();
        let present = current_version(&dir, "f.txt");
        // Success with a disk version -> Present(version).
        assert_eq!(
            read_observation(&Ok("contents".to_string()), present.clone()),
            Some(Observation::Present(present.unwrap()))
        );
        // Failure with no disk version (missing) -> Absent.
        assert_eq!(read_observation(&Err(ToolError::new("read", "nope")), None), Some(Observation::Absent));
        // Failure with a disk version (e.g. too large / directory) -> leave state untouched.
        assert_eq!(read_observation(&Err(ToolError::new("read", "big")), Some(FsVersion::default())), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Observation policy -------------------------------------------------

    #[test]
    fn unseen_write_creates_but_unseen_edit_is_rejected() {
        let dir = temp_dir("unseen");
        let state = ObservedState::new();

        // Unseen + absent -> write creates the file.
        assert!(run_write_file(&dir, "new.txt", "hi", &state).is_ok());
        assert!(dir.join("new.txt").exists());

        // A fresh state that has never seen the file cannot edit it.
        let fresh = ObservedState::new();
        let err = run_edit_file(&dir, "new.txt", "h", "H", false, &fresh).unwrap_err();
        assert!(err.as_content().contains("reading"), "unseen edit rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unseen_existing_file_requires_reading_first() {
        let dir = temp_dir("unseen-existing");
        std::fs::write(dir.join("present.txt"), "x").unwrap();
        let state = ObservedState::new(); // has never read anything
        let err = run_write_file(&dir, "present.txt", "y", &state).unwrap_err();
        assert!(err.as_content().contains("read it first"), "unseen existing write rejected: {}", err.as_content());
        assert_eq!(std::fs::read_to_string(dir.join("present.txt")).unwrap(), "x", "the file is untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn present_write_replaces_when_version_matches() {
        let dir = temp_dir("present");
        std::fs::write(dir.join("f.txt"), "one").unwrap();
        let state = ObservedState::new();
        // Simulate a prior successful read recording the version.
        if let Some(v) = current_version(&dir, "f.txt") {
            state.record(&dir, "f.txt", Observation::Present(v));
        }
        let out = run_write_file(&dir, "f.txt", "two", &state).expect("replace");
        assert!(out.contains("Updated"), "replace reports Updated: {out}");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "two");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn present_write_is_rejected_when_external_version_changed() {
        let dir = temp_dir("stale");
        std::fs::write(dir.join("f.txt"), "one").unwrap();
        let state = ObservedState::new();
        if let Some(v) = current_version(&dir, "f.txt") {
            state.record(&dir, "f.txt", Observation::Present(v));
        }
        // A concurrent external write changes the disk version out from under us.
        std::fs::write(dir.join("f.txt"), "tampered").unwrap();
        let err = run_write_file(&dir, "f.txt", "two", &state).unwrap_err();
        assert!(err.as_content().contains("changed on disk"), "stale version rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_unseen_and_absent_are_rejected() {
        let dir = temp_dir("edit-guard");
        let unseen = ObservedState::new();
        let unseen_err = run_edit_file(&dir, "missing.txt", "a", "b", false, &unseen).unwrap_err();
        assert!(unseen_err.as_content().contains("reading"), "unseen edit rejected: {}", unseen_err.as_content());

        // Absent: a prior read reported the file does not exist (the read handler
        // records `Absent` for a missing file). Simulate that observation directly.
        let absent = ObservedState::new();
        absent.record(&dir, "missing.txt", Observation::Absent);
        let absent_err = run_edit_file(&dir, "missing.txt", "a", "b", false, &absent).unwrap_err();
        assert!(absent_err.as_content().contains("not found"), "absent edit rejected: {}", absent_err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_present_matches_and_guards_version() {
        let dir = temp_dir("edit-good");
        std::fs::write(dir.join("f.txt"), "foo bar foo").unwrap();
        let state = ObservedState::new();
        if let Some(v) = current_version(&dir, "f.txt") {
            state.record(&dir, "f.txt", Observation::Present(v));
        }
        // Single occurrence by default (the "bar").
        let out = run_edit_file(&dir, "f.txt", "bar", "BAZ", false, &state).expect("edit");
        assert!(out.contains("updated successfully"), "edit success report: {out}");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "foo BAZ foo");

        // A subsequent edit with the stale in-memory version is rejected.
        std::fs::write(dir.join("f.txt"), "foo BAZ foo changed").unwrap();
        let stale = run_edit_file(&dir, "f.txt", "BAZ", "X", false, &state).unwrap_err();
        assert!(stale.as_content().contains("modified since it was read"), "stale edit rejected: {}", stale.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_missing_string_is_reported() {
        let dir = temp_dir("edit-missing");
        std::fs::write(dir.join("f.txt"), "hello").unwrap();
        let state = ObservedState::new();
        if let Some(v) = current_version(&dir, "f.txt") {
            state.record(&dir, "f.txt", Observation::Present(v));
        }
        let err = run_edit_file(&dir, "f.txt", "nope", "x", false, &state).unwrap_err();
        assert!(err.as_content().contains("could not find"), "missing edit rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_replaces_all_when_requested() {
        let dir = temp_dir("edit-all");
        std::fs::write(dir.join("f.txt"), "a a a").unwrap();
        let state = ObservedState::new();
        if let Some(v) = current_version(&dir, "f.txt") {
            state.record(&dir, "f.txt", Observation::Present(v));
        }
        run_edit_file(&dir, "f.txt", "a", "b", true, &state).expect("replace all");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "b b b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_leaves_no_temp_files() {
        let dir = temp_dir("atomic");
        let state = ObservedState::new();
        run_write_file(&dir, "f.txt", "data", &state).expect("write");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().file_name().is_some_and(|n| n.to_string_lossy().contains(".tmp.")))
            .collect();
        assert!(leftovers.is_empty(), "no staging temp files should remain: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Discovery: glob + grep ---------------------------------------------

    /// Write `name` under `dir` and wait just long enough that its mtime is strictly
    /// greater than the previous file, so "most-recently-modified" is well defined.
    fn write_seq(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }

    #[test]
    fn sort_key_orders_recent_first_ties_by_path() {
        let key = |sec: i64, nsec: u32, path: &str| MtimeKey { sec, nsec, path: path.to_string() };
        // Most-recently-modified first (300, 200, 100).
        let mut keys = vec![key(100, 0, "old"), key(300, 0, "mid"), key(200, 0, "new")];
        keys.sort_by(mtime_key_order);
        assert_eq!(
            keys.iter().map(|k| k.path.as_str()).collect::<Vec<_>>(),
            vec!["mid", "new", "old"],
            "higher mtime sorts first"
        );
        // Identical mtimes break ties by path ascending.
        let mut tied = vec![key(500, 0, "zeta"), key(500, 0, "alpha")];
        tied.sort_by(mtime_key_order);
        assert_eq!(
            tied.iter().map(|k| k.path.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "zeta"],
            "ties break by path ascending"
        );
        // Files that cannot be stat-ed (i64::MIN mtime) sort last.
        let mut with_unstat = vec![key(0, 0, "a"), MtimeKey { sec: i64::MIN, nsec: 0, path: "b".into() }];
        with_unstat.sort_by(mtime_key_order);
        assert_eq!(
            with_unstat.iter().map(|k| k.path.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"],
            "unstat-able files sort last"
        );
    }

    #[test]
    fn excludes_vcs_component_detects_vcs_dirs_only() {
        assert!(excludes_vcs_component(Path::new("src/.git/config")), ".git is excluded");
        assert!(excludes_vcs_component(Path::new("src/sub/.svn/entries")), ".svn is excluded");
        assert!(!excludes_vcs_component(Path::new("src/app.log")), "a normal path is not excluded");
        assert!(!excludes_vcs_component(Path::new("notes.txt")), "a normal name is not excluded");
    }

    #[test]
    fn render_grep_groups_truncates_and_caps() {
        let raw = "src/app.log:3:service started successfully\nsrc/app.log:14:something else\nnotes.txt:5:checklist item verified\n";
        let rendered = render_grep(raw);
        assert_eq!(
            rendered,
            "src/app.log:\n    3: service started successfully\n    14: something else\n\nnotes.txt:\n    5: checklist item verified\n",
            "grouped by path in first-appearance order, blank line between groups"
        );
        // A long line is truncated to the byte cap with the spec suffix.
        let long = "f.log:1:".to_string() + &"x".repeat(2001);
        let r = render_grep(&long);
        assert!(r.contains("... (line truncated to 2000 chars)"), "long line truncated: {r}");
        // The match cap is enforced: 251 inputs keep exactly the top 250 — the 250th
        // (index 249) survives, the 251st (index 250) is dropped. (Plus the group
        // header, so total output lines is 251.)
        let mut many = String::new();
        for i in 0..251usize {
            many.push_str(&format!("f.log:{i}:match {i}\n"));
        }
        let capped = render_grep(&many);
        assert!(capped.contains("    249: match 249"), "the 250th match is retained");
        assert!(!capped.contains("    250: match 250"), "the 251st match is dropped by the cap");
        // Empty input reports no matches.
        assert_eq!(render_grep(""), "(no matches.)");
    }

    #[test]
    fn run_glob_excludes_vcs_and_is_capped() {
        let dir = temp_dir("glob-cap");
        // 150 matching files plus a VCS directory that must never surface.
        for i in 0..150usize {
            std::fs::write(dir.join(format!("f{i}.log")), "x").unwrap();
        }
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git").join("config"), "vcs").unwrap();

        let out = run_glob(&dir, "*.log").expect("glob");
        assert_eq!(out.lines().count(), GLOB_MAX_RESULTS, "glob is capped at GLOB_MAX_RESULTS");
        assert!(out.lines().all(|l| l.ends_with(".log")), "every result is a .log file");
        assert!(!out.contains(".git"), "VCS contents are never surfaced");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_glob_orders_most_recent_first() {
        let dir = temp_dir("glob-order");
        // Written in this order, so mid.log ends up the most recently modified.
        write_seq(&dir, "old.log", "a");
        write_seq(&dir, "new.log", "b");
        write_seq(&dir, "mid.log", "c");
        let out = run_glob(&dir, "*.log").expect("glob");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["mid.log", "new.log", "old.log"], "most-recently-modified first");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_glob_no_match_reports_nothing() {
        let dir = temp_dir("glob-none");
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        assert_eq!(run_glob(&dir, "*.nope").expect("glob"), "(no matches.)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_edit_tool_reports_the_applied_change_as_result_metadata() {
        // The handler records the applied hunks beside its one-sentence result: the browser draws a
        // diff card from them, and the model still reads exactly the sentence it always did.
        let dir = temp_dir("edit-meta");
        let file = dir.join("app.py");
        let before = (1..=40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        std::fs::write(&file, &before).unwrap();
        let state = FileSystemState::new();
        let tools = filesystem_tools(state.clone(), Arc::new(|_| true), test_policy(), test_homes());
        let read = tools.iter().find(|t| t.name() == READ_FILE_TOOL_NAME).unwrap();
        let edit = tools.iter().find(|t| t.name() == EDIT_FILE_TOOL_NAME).unwrap();
        let caller = CallerContext::human_session("s1").with_workspace_root(Some(dir.clone()));
        read.spawn("c0".to_string(), serde_json::json!({ "file_path": "app.py" }), caller.clone()).await.expect("read");

        let meta = harness_tools::ToolMetaStore::new();
        let out = edit
            .spawn_tracked(
                "call-edit".to_string(),
                serde_json::json!({ "file_path": "app.py", "old_string": "line 20", "new_string": "line 20 CHANGED" }),
                caller,
                meta.clone(),
            )
            .await
            .expect("edit");
        assert_eq!(out, "The file app.py has been updated successfully.", "the model-facing text is unchanged");

        let recorded = meta.take("call-edit").expect("the applied change was reported");
        let hunk = &recorded["diffs"][0];
        assert_eq!(hunk["path"], serde_json::json!("app.py"));
        assert_eq!(hunk["oldText"], serde_json::json!("line 17\nline 18\nline 19\nline 20\nline 21\nline 22\nline 23"));
        assert_eq!(hunk["newText"], serde_json::json!("line 17\nline 18\nline 19\nline 20 CHANGED\nline 21\nline 22\nline 23"));
        assert!(!serde_json::to_string(&recorded).unwrap().contains("line 5\n"), "untouched lines are not reported");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_accepts_a_file_path_as_its_search_base() {
        // The reported failure: `grep` documents `path` as a "File or directory path to search in",
        // but its search base was used as ripgrep's *working directory*, so handing it a file died
        // with the opaque `could not run grep: Not a directory (os error 20)`.
        let dir = temp_dir("grep-file");
        std::fs::write(dir.join("Game.cpp"), "setFillColor(sf::Color::Red);\nclear();\n").unwrap();
        std::fs::write(dir.join("Other.cpp"), "setFillColor(sf::Color::Blue);\n").unwrap();
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), test_policy(), test_homes());
        let grep = tools.iter().find(|t| t.name() == GREP_TOOL_NAME).unwrap();
        let caller = CallerContext::human_session("s1").with_workspace_root(Some(dir.clone()));
        let out = grep
            .spawn(
                "c1".to_string(),
                serde_json::json!({ "pattern": "setFillColor|clear", "path": "Game.cpp" }),
                caller,
            )
            .await
            .expect("grepping a file must work");
        assert!(out.contains("Game.cpp"), "the file it was given is searched: {out}");
        assert!(out.contains("setFillColor"), "{out}");
        assert!(out.contains("clear"), "{out}");
        assert!(!out.contains("Other.cpp"), "the siblings are not searched: {out}");

        // The shape the report used: an *absolute* path to one file (Rust's `join` replaces the base
        // with an absolute argument, so this is the same code path — and it must stay inside the
        // policy, which is checked on the file itself).
        let absolute = dir.join("Game.cpp").to_string_lossy().into_owned();
        let out = grep
            .spawn(
                "c2".to_string(),
                serde_json::json!({ "pattern": "setFillColor|sf::Color\\(|setBackground|clear", "path": absolute }),
                CallerContext::human_session("s1").with_workspace_root(Some(dir.clone())),
            )
            .await
            .expect("grepping one file by absolute path works");
        assert!(out.contains("setFillColor") && out.contains("clear"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_reports_a_missing_search_base_in_its_own_words() {
        let dir = temp_dir("grep-missing");
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), test_policy(), test_homes());
        let grep = tools.iter().find(|t| t.name() == GREP_TOOL_NAME).unwrap();
        let caller = CallerContext::human_session("s1").with_workspace_root(Some(dir.clone()));
        let err = grep
            .spawn("c1".to_string(), serde_json::json!({ "pattern": "x", "path": "nope.cpp" }), caller)
            .await
            .expect_err("a missing search base is an error");
        let message = err.as_content();
        assert!(message.contains("cannot search"), "the tool names the problem: {message}");
        assert!(message.contains("nope.cpp"), "and the path it was given: {message}");
        assert!(!message.contains("could not run grep"), "not a raw spawn failure: {message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn glob_refuses_a_file_search_base_with_a_clear_message() {
        // `glob` walks a tree, so a file is a mistake — named as one, rather than the OS's
        // `Not a directory (os error 20)` leaking out of the child process.
        let dir = temp_dir("glob-file");
        std::fs::write(dir.join("Game.cpp"), "int main() {}\n").unwrap();
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), test_policy(), test_homes());
        let glob = tools.iter().find(|t| t.name() == GLOB_TOOL_NAME).unwrap();
        let caller = CallerContext::human_session("s1").with_workspace_root(Some(dir.clone()));
        let err = glob
            .spawn("c1".to_string(), serde_json::json!({ "pattern": "*.cpp", "path": "Game.cpp" }), caller)
            .await
            .expect_err("a file is not a glob base");
        let message = err.as_content();
        assert!(message.contains("not a directory"), "{message}");
        assert!(message.contains("Game.cpp"), "the message names the path: {message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_grep_matches_grouped_by_file() {
        let dir = temp_dir("grep");
        std::fs::write(dir.join("app.log"), "noise\nservice started successfully\nmore\nservice stopped\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "checklist item verified\n").unwrap();
        let out = run_grep(&dir, "service started", "").expect("grep");
        assert_eq!(out, "app.log:\n    2: service started successfully\n");
        let multi = run_grep(&dir, "service", "").expect("grep");
        assert_eq!(
            multi,
            "app.log:\n    2: service started successfully\n    4: service stopped\n",
            "both service matches in app.log, grouped, numbered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_grep_respects_include_filter() {
        let dir = temp_dir("grep-include");
        std::fs::write(dir.join("a.log"), "hello world\n").unwrap();
        std::fs::write(dir.join("b.txt"), "hello world\n").unwrap();
        // With include "*.log" only a.log should match.
        let out = run_grep(&dir, "hello", "*.log").expect("grep");
        assert!(out.starts_with("a.log:"), "include filter narrows to *.log: {out}");
        assert!(!out.contains("b.txt"), "b.txt is excluded by the include filter");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_grep_no_match_reports_nothing() {
        let dir = temp_dir("grep-none");
        std::fs::write(dir.join("a.log"), "hello\n").unwrap();
        assert_eq!(run_grep(&dir, "goodbye", "").expect("grep"), "(no matches.)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovery_tool_schemas_describe_required_arguments() {
        let glob = glob_tool(test_policy(), test_homes());
        assert_eq!(glob.name(), GLOB_TOOL_NAME);
        assert_eq!(glob.parameters()["required"], serde_json::json!(["pattern"]));
        assert_eq!(glob.parameters()["properties"]["pattern"]["type"], serde_json::json!("string"));

        let grep = grep_tool(test_policy(), test_homes());
        assert_eq!(grep.name(), GREP_TOOL_NAME);
        assert_eq!(grep.parameters()["required"], serde_json::json!(["pattern"]));
        assert!(grep.parameters()["properties"].as_object().unwrap().contains_key("include"));

        let sre = str_replace_editor_tool(FileSystemState::new(), test_policy(), test_homes());
        assert_eq!(sre.name(), STR_REPLACE_EDITOR_TOOL_NAME);
        assert_eq!(
            sre.parameters()["required"],
            serde_json::json!(["command", "file_path"]),
            "the family names a file `file_path` everywhere (a model that has learned that reaches for it first)"
        );
        assert!(sre.parameters()["properties"]["file_path"].is_object());
        assert_eq!(sre.parameters()["properties"]["command"]["enum"], serde_json::json!(["view", "create", "str_replace", "insert"]));

        let img = read_image_tool(Arc::new(|_| true), test_policy(), test_homes());
        assert_eq!(img.name(), READ_IMAGE_TOOL_NAME);
        assert_eq!(img.parameters()["required"], serde_json::json!(["file_path"]));
        assert_eq!(img.parameters()["properties"]["file_path"]["type"], serde_json::json!("string"));

        // The shared set is read, write, edit, str_replace_editor, read_image, glob, grep.
        assert_eq!(filesystem_tools(FileSystemState::new(), Arc::new(|_| true), test_policy(), test_homes()).len(), 7);
    }

    // --- the path argument's two names --------------------------------------

    /// A caller scoped to a workspace directory.
    fn caller_in(dir: &Path) -> CallerContext {
        CallerContext::human_session("s1").with_workspace_root(Some(dir.to_path_buf()))
    }

    #[tokio::test]
    async fn the_editor_takes_the_file_path_key_and_its_alias() {
        // Regression: the model reached for `file_path` (the key `read`/`write`/`edit` declare,
        // and the one tool-use training data uses) while `str_replace_editor` declared `path`,
        // so the call died with `missing required string argument "path"` — a dead end, since
        // the schema in front of the model was the one it had already ignored.
        let dir = temp_dir("sre-path-alias");
        std::fs::write(dir.join("f.txt"), "alpha\nbeta\n").unwrap();
        let editor = str_replace_editor_tool(FileSystemState::new(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        // The canonical key…
        let out = editor
            .spawn("c1".to_string(), serde_json::json!({ "command": "view", "file_path": "f.txt" }), caller.clone())
            .await
            .expect("view with the canonical key");
        assert!(out.contains("alpha"), "{out}");

        // …and the alias a model may send instead.
        let out = editor
            .spawn("c2".to_string(), serde_json::json!({ "command": "view", "path": "f.txt" }), caller.clone())
            .await
            .expect("view with the alias");
        assert!(out.contains("alpha"), "{out}");

        // Neither name is still an error, and the error names the canonical one so a retry can
        // succeed.
        let err = editor
            .spawn("c3".to_string(), serde_json::json!({ "command": "view" }), caller)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("\"file_path\""), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_file_tools_take_the_path_alias_too() {
        // The reverse tolerance, so a model that learned `path` is not punished either.
        let dir = temp_dir("file-path-alias");
        let state = FileSystemState::new();
        let write = write_file_tool(state.clone(), test_policy(), test_homes());
        let read = read_file_tool(state.clone(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        write
            .spawn("c1".to_string(), serde_json::json!({ "path": "note.txt", "content": "hello" }), caller.clone())
            .await
            .expect("write with the alias");
        let out = read
            .spawn("c2".to_string(), serde_json::json!({ "path": "note.txt" }), caller.clone())
            .await
            .expect("read with the alias");
        assert!(out.contains("hello"), "{out}");
        // The canonical key is unaffected, and a blank path is the same as a missing one.
        assert!(read.spawn("c3".to_string(), serde_json::json!({ "file_path": "note.txt" }), caller.clone()).await.is_ok());
        let blank = read.spawn("c4".to_string(), serde_json::json!({ "file_path": "   " }), caller).await.unwrap_err();
        assert!(blank.to_string().contains("missing required"), "{blank}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- `read`'s window (`offset` / `limit`) ------------------------------------
    //
    // The tool has always advertised `offset` and `limit`; it used to ignore both and return the
    // whole file, which a long file's context policy then pruned to its first and last thousand
    // characters — the one region a caller asking for a window actually needed. These pin the
    // window, its caps and the line that says how to continue.

    /// A fixture of `count` lines, `line N` each, in a fresh temp dir.
    fn numbered_lines(name: &str, count: usize) -> std::path::PathBuf {
        let dir = temp_dir(name);
        let body: String = (1..=count).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.join("f.txt"), body).unwrap();
        dir
    }

    /// The offset the result says to continue from, if it was capped.
    fn continuation(output: &str) -> Option<usize> {
        output
            .lines()
            .find_map(|line| line.strip_prefix("(Output capped."))
            .and_then(|line| line.rsplit_once("Use offset="))
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    }

    #[tokio::test]
    async fn read_returns_the_window_it_is_asked_for() {
        let dir = numbered_lines("read-window", 10);
        let read = read_file_tool(FileSystemState::new(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        let out = read
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "f.txt", "offset": 3, "limit": 2 }), caller.clone())
            .await
            .expect("a window");
        assert!(out.contains("  3│line 3\n"), "{out}");
        assert!(out.contains("  4│line 4\n"), "{out}");
        for absent in ["line 2\n", "line 5\n", "line 1\n"] {
            assert!(!out.contains(absent), "outside the window: {absent:?} in {out}");
        }
        // …and the window says where to pick up, so a long file is read in steps instead of guessed
        // at with `sed -n`.
        assert_eq!(continuation(&out), Some(5), "{out}");

        // A window that reaches the end needs no footer.
        let out = read
            .spawn("c2".to_string(), serde_json::json!({ "file_path": "f.txt", "offset": 9, "limit": 50 }), caller.clone())
            .await
            .expect("a window");
        assert!(out.contains("  9│line 9\n") && out.contains(" 10│line 10\n"), "{out}");
        assert_eq!(continuation(&out), None, "no continuation past the last line: {out}");

        // The default window is `READ_LIMIT` lines from line 1: a file that fits comes back whole.
        let out = read.spawn("c3".to_string(), serde_json::json!({ "file_path": "f.txt" }), caller).await.expect("the default window");
        assert!(out.contains("  1│line 1\n") && out.contains(" 10│line 10\n"), "{out}");
        assert_eq!(continuation(&out), None, "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_caps_the_window_and_names_the_next_offset() {
        // More lines than one window holds: the result stops at the cap and says where to continue,
        // rather than sending the whole file and letting the context policy cut it in half.
        let dir = numbered_lines("read-cap", READ_LIMIT + 50);
        let read = read_file_tool(FileSystemState::new(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        let out = read.spawn("c1".to_string(), serde_json::json!({ "file_path": "f.txt" }), caller.clone()).await.expect("a capped window");
        assert!(out.contains(&format!("{READ_LIMIT:>3}│line {READ_LIMIT}\n")), "the last line of the window: {out}");
        assert!(!out.contains(&format!("line {}\n", READ_LIMIT + 1)), "past the window: {out}");
        assert_eq!(continuation(&out), Some(READ_LIMIT + 1), "{out}");
        assert!(out.len() < READ_MAX_BYTES * 2, "the window is bounded, footer included: {} bytes", out.len());

        // Continuing from it reaches the end, and the end needs no footer.
        let out = read
            .spawn("c2".to_string(), serde_json::json!({ "file_path": "f.txt", "offset": READ_LIMIT + 1 }), caller)
            .await
            .expect("the rest");
        assert!(out.contains(&format!("line {}\n", READ_LIMIT + 50)), "{out}");
        assert_eq!(continuation(&out), None, "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_bounds_a_window_by_bytes_and_windows_a_file_too_large_to_show_whole() {
        // A window is bounded by bytes as well as lines, and a file bigger than one window is still
        // **readable** — the read used to refuse anything over its cap outright, which left a long
        // file to `grep` and `sed`.
        let dir = temp_dir("read-bytes");
        let long: String = (1..=1200).map(|i| format!("{i:04} {}\n", "x".repeat(60))).collect();
        std::fs::write(dir.join("big.txt"), &long).unwrap();
        assert!(long.len() > READ_MAX_BYTES, "the fixture must not fit one window: {} bytes", long.len());
        let read = read_file_tool(FileSystemState::new(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        let out = read.spawn("c1".to_string(), serde_json::json!({ "file_path": "big.txt" }), caller.clone()).await.expect("the first window");
        assert!(out.contains("0001 "), "the window starts at the file's first line: {}", &out[..120.min(out.len())]);
        assert!(!out.contains("1200 "), "…and stops before the end: {out}");
        let next = continuation(&out).expect("a byte-capped window says how to continue");
        assert!(next > 1 && next < 1200, "a real offset: {next}");

        let out = read
            .spawn("c2".to_string(), serde_json::json!({ "file_path": "big.txt", "offset": next }), caller)
            .await
            .expect("the rest of it");
        assert!(out.contains("1200 "), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_caps_a_single_long_line_and_an_out_of_range_offset() {
        let dir = temp_dir("read-limits");
        std::fs::write(dir.join("one.txt"), format!("{}\nsecond\n", "z".repeat(READ_MAX_LINE_LENGTH + 500))).unwrap();
        let read = read_file_tool(FileSystemState::new(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        let out = read.spawn("c1".to_string(), serde_json::json!({ "file_path": "one.txt" }), caller.clone()).await.expect("a capped line");
        assert!(out.contains(&format!("... (line truncated to {READ_MAX_LINE_LENGTH} chars)")), "{out}");
        assert!(out.contains("  2│second\n"), "the line after it is untouched: {out}");

        // An offset past the last line names the line count, so the caller can fix the call.
        let err = read
            .spawn("c2".to_string(), serde_json::json!({ "file_path": "one.txt", "offset": 99 }), caller.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("offset 99 is out of range") && err.to_string().contains("(2 lines)"), "{err}");

        // A malformed window is the caller's mistake, not a silent default.
        for bad in [serde_json::json!({ "file_path": "one.txt", "offset": 0 }), serde_json::json!({ "file_path": "one.txt", "limit": -1 }), serde_json::json!({ "file_path": "one.txt", "limit": 1.5 })] {
            let err = read.spawn("c3".to_string(), bad.clone(), caller.clone()).await.unwrap_err();
            assert!(err.to_string().contains("must be a positive integer"), "{bad} → {err}");
        }
        // …and a limit beyond the cap is refused by name.
        let err = read
            .spawn("c4".to_string(), serde_json::json!({ "file_path": "one.txt", "limit": READ_LIMIT + 1 }), caller)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(&format!("limit must be between 1 and {READ_LIMIT}")), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_windowed_read_observes_the_whole_file() {
        // The guard a `write`/`edit` checks is the file's **version**, not how much of it a caller
        // saw: reading one window authorizes editing anywhere in an unchanged file. That is what
        // makes a window a way to work on a long file rather than a trap.
        let dir = numbered_lines("read-window-edit", 20);
        let state = FileSystemState::new();
        let tools = filesystem_tools(state.clone(), Arc::new(|_| true), test_policy(), test_homes());
        let read = tools.iter().find(|t| t.name() == READ_FILE_TOOL_NAME).unwrap();
        let edit = tools.iter().find(|t| t.name() == EDIT_FILE_TOOL_NAME).unwrap();
        let caller = caller_in(&dir);

        read.spawn("c1".to_string(), serde_json::json!({ "file_path": "f.txt", "offset": 1, "limit": 2 }), caller.clone())
            .await
            .expect("a window");
        let out = edit
            .spawn(
                "c2".to_string(),
                serde_json::json!({ "file_path": "f.txt", "old_string": "line 18", "new_string": "line 18 CHANGED" }),
                caller,
            )
            .await
            .expect("an edit far from the window, on a file whose version did not change");
        assert!(out.contains("updated successfully"), "{out}");
        assert!(std::fs::read_to_string(dir.join("f.txt")).unwrap().contains("line 18 CHANGED"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_contents_argument_answers_to_both_names_too() {
        // Regression: `write` takes `content` while `str_replace_editor`'s `create` takes
        // `file_text` — the identical thing under two names, both schemas in front of the model
        // at once. A model that reached for the other tool's name got `missing required string
        // argument "content"` and no way to see why.
        let dir = temp_dir("content-alias");
        let state = FileSystemState::new();
        let write = write_file_tool(state.clone(), test_policy(), test_homes());
        let editor = str_replace_editor_tool(state.clone(), test_policy(), test_homes());
        let read = read_file_tool(state.clone(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        // `write` with its canonical `content`…
        write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "a.txt", "content": "canonical" }), caller.clone())
            .await
            .expect("write with `content`");
        // …and with the editor's `file_text`.
        write
            .spawn("c2".to_string(), serde_json::json!({ "file_path": "b.txt", "file_text": "aliased" }), caller.clone())
            .await
            .expect("write with `file_text`");
        assert!(std::fs::read_to_string(dir.join("b.txt")).unwrap().contains("aliased"));

        // The editor's `create` takes its canonical `file_text`, and also `content`.
        editor
            .spawn("c3".to_string(), serde_json::json!({ "command": "create", "file_path": "c.txt", "file_text": "one" }), caller.clone())
            .await
            .expect("create with `file_text`");
        editor
            .spawn("c4".to_string(), serde_json::json!({ "command": "create", "file_path": "d.txt", "content": "two" }), caller.clone())
            .await
            .expect("create with `content`");
        assert!(std::fs::read_to_string(dir.join("d.txt")).unwrap().contains("two"));

        // An empty file is legitimate — a blank value is *present*, unlike a blank path.
        write
            .spawn("c5".to_string(), serde_json::json!({ "file_path": "empty.txt", "content": "" }), caller.clone())
            .await
            .expect("write an empty file");
        assert_eq!(std::fs::read_to_string(dir.join("empty.txt")).unwrap(), "");

        // Neither name is still an error, and it names the canonical key so a retry can succeed.
        let err = write
            .spawn("c6".to_string(), serde_json::json!({ "file_path": "e.txt" }), caller.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("\"content\""), "{err}");
        let err = editor
            .spawn("c7".to_string(), serde_json::json!({ "command": "create", "file_path": "f.txt" }), caller.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("\"file_text\""), "{err}");

        // The advertised names are unchanged, and each says what it is.
        let params = write.parameters();
        assert_eq!(params["required"], serde_json::json!(["file_path", "content"]));
        assert!(
            params["properties"]["content"]["description"].as_str().unwrap().contains("complete contents"),
            "the schema states what `content` is: {params}"
        );
        let editor_params = editor.parameters();
        assert_eq!(editor_params["required"], serde_json::json!(["command", "file_path"]));
        assert!(
            editor_params["properties"]["file_text"]["description"].as_str().unwrap().contains("`write` takes as `content`"),
            "the editor's schema names the other tool's word for the same thing: {editor_params}"
        );
        // Both tools actually wrote what was asked.
        let out = read.spawn("c8".to_string(), serde_json::json!({ "file_path": "a.txt" }), caller).await.expect("read back");
        assert!(out.contains("canonical"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- the replacement arguments' two names -------------------------------

    #[tokio::test]
    async fn the_editor_takes_the_old_string_and_new_string_aliases() {
        // Regression: `edit` declares `old_string`/`new_string` while `str_replace_editor`
        // declares `old_str`/`new_str` for the identical thing. Both schemas are in front of the
        // model at once, so a call that used the other tool's spelling must be understood instead
        // of dying on an argument it cannot see.
        let dir = temp_dir("sre-replacement-alias");
        std::fs::write(dir.join("f.txt"), "alpha\nbeta\n").unwrap();
        let state = FileSystemState::new();
        let read = read_file_tool(state.clone(), test_policy(), test_homes());
        let editor = str_replace_editor_tool(state.clone(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        // Observe the file on the same session, as a real call sequence would.
        read.spawn("c1".to_string(), serde_json::json!({ "file_path": "f.txt" }), caller.clone()).await.expect("read");

        // `str_replace` with `edit`'s spelling, alongside the null placeholders a foreign schema
        // encourages for the arguments this command does not use.
        let out = editor
            .spawn(
                "c2".to_string(),
                serde_json::json!({
                    "command": "str_replace",
                    "path": "f.txt",
                    "old_string": "alpha",
                    "new_string": "gamma",
                    "file_text": null,
                    "insert_line": null,
                    "view_range": null
                }),
                caller.clone(),
            )
            .await
            .expect("str_replace with `old_string`/`new_string`");
        assert!(out.contains("updated"), "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "gamma\nbeta\n");

        // `insert` names the same replacement `new_str`; the alias is understood there too.
        let out = editor
            .spawn(
                "c3".to_string(),
                serde_json::json!({ "command": "insert", "path": "f.txt", "new_string": "mid\n", "insert_line": 1 }),
                caller.clone(),
            )
            .await
            .expect("insert with `new_string`");
        assert!(out.contains("Insert OK"), "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "gamma\nmid\nbeta\n");

        // The canonical names stay the advertised ones; the aliases are understood, not declared.
        let params = editor.parameters();
        let props = params["properties"].as_object().unwrap();
        assert_eq!(params["required"], serde_json::json!(["command", "file_path"]));
        assert!(props.contains_key("old_str") && props.contains_key("new_str"), "{params}");
        assert!(!props.contains_key("old_string") && !props.contains_key("new_string"), "{params}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_edit_tool_takes_the_old_str_and_new_str_aliases() {
        // The reverse tolerance, so a model that learned the editor's spelling is not punished
        // for sending it to `edit`.
        let dir = temp_dir("edit-replacement-alias");
        std::fs::write(dir.join("f.txt"), "alpha\nbeta\n").unwrap();
        let state = FileSystemState::new();
        let read = read_file_tool(state.clone(), test_policy(), test_homes());
        let edit = edit_file_tool(state.clone(), test_policy(), test_homes());
        let caller = caller_in(&dir);

        read.spawn("c1".to_string(), serde_json::json!({ "file_path": "f.txt" }), caller.clone()).await.expect("read");
        let out = edit
            .spawn("c2".to_string(), serde_json::json!({ "path": "f.txt", "old_str": "beta", "new_str": "delta" }), caller.clone())
            .await
            .expect("edit with `old_str`/`new_str`");
        assert!(out.contains("updated"), "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "alpha\ndelta\n");

        // Neither name is still an error, and the error names the canonical key so a retry can
        // succeed.
        let err = edit
            .spawn("c3".to_string(), serde_json::json!({ "file_path": "f.txt", "new_str": "x" }), caller.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("\"old_string\""), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_discovery_tools_take_file_path_as_their_search_base() {
        let dir = temp_dir("glob-path-alias");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("sub/only.txt"), "found me").unwrap();
        let glob = glob_tool(test_policy(), test_homes());
        let grep = grep_tool(test_policy(), test_homes());
        let caller = caller_in(&dir);

        // `path` is the schema's name for the base…
        let scoped = glob
            .spawn("c1".to_string(), serde_json::json!({ "pattern": "**/*.txt", "path": "sub" }), caller.clone())
            .await
            .expect("glob with `path`");
        assert!(scoped.contains("only.txt"), "{scoped}");

        // …and `file_path` is understood as the same thing, so a model that sends it searches
        // where it meant to instead of silently searching the whole workspace.
        let aliased = glob
            .spawn("c2".to_string(), serde_json::json!({ "pattern": "**/*.txt", "file_path": "sub" }), caller.clone())
            .await
            .expect("glob with the alias");
        assert!(aliased.contains("only.txt"), "{aliased}");
        let empty = glob
            .spawn("c3".to_string(), serde_json::json!({ "pattern": "**/*.txt", "file_path": "empty" }), caller.clone())
            .await
            .expect("glob scoped to an empty directory");
        assert!(!empty.contains("only.txt"), "the base was actually honoured: {empty}");

        let hits = grep
            .spawn("c4".to_string(), serde_json::json!({ "pattern": "found me", "file_path": "sub" }), caller)
            .await
            .expect("grep with the alias");
        assert!(hits.contains("only.txt"), "{hits}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- str_replace_editor -------------------------------------------------

    /// Simulate a prior successful `read` recording the version token for `path`.
    fn observe_present(state: &ObservedState, dir: &Path, path: &str) {
        if let Some(v) = current_version(dir, path) {
            state.record(dir, path, Observation::Present(v));
        }
    }

    #[test]
    fn str_replace_editor_view_file_renders_line_numbers() {
        let dir = temp_dir("sre-view");
        std::fs::write(dir.join("f.txt"), "alpha\nbeta\ngamma").unwrap();
        let out = run_str_replace_editor(&dir, "f.txt", "view", &serde_json::json!({ "path": "f.txt" }), &ObservedState::new())
            .expect("view file");
        assert_eq!(out, "  1\talpha\n  2\tbeta\n  3\tgamma");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_view_file_respects_range() {
        let dir = temp_dir("sre-view-range");
        std::fs::write(dir.join("f.txt"), "a\nb\nc").unwrap();
        let out = run_str_replace_editor(&dir, "f.txt", "view", &serde_json::json!({ "view_range": [2, 3] }), &ObservedState::new())
            .expect("view range");
        assert_eq!(out, "  2\tb\n  3\tc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_view_missing_path_errors() {
        let dir = temp_dir("sre-view-missing");
        let err = run_str_replace_editor(&dir, "nope.txt", "view", &serde_json::json!({}), &ObservedState::new()).unwrap_err();
        assert!(err.as_content().contains("No such file"), "missing view target rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_view_clips_a_large_file_and_says_how_to_read_more() {
        // A `view` is the whole file, and a whole file is what a row (and the next request) must not
        // be handed: past the cap the answer is clipped and the caller is told to narrow the range —
        // which is a real way to read any part of the file, so nothing is unreachable.
        let dir = temp_dir("sre-view-clip");
        let body: String = (1..=2000).map(|i| format!("line {i} of a long file, padded to be worth clipping\n")).collect();
        std::fs::write(dir.join("big.txt"), &body).unwrap();
        let out = run_str_replace_editor(&dir, "big.txt", "view", &serde_json::json!({}), &ObservedState::new()).expect("view");
        assert!(out.chars().count() < VIEW_MAX_CHARS + 200, "the answer is bounded: {} chars", out.chars().count());
        assert!(out.contains("  1\tline 1 of a long file"), "it starts at the file's first line");
        assert!(out.contains(&format!("view clipped at {VIEW_MAX_CHARS} characters")), "the clip says so: {}", &out[out.len() - 160..]);
        assert!(!out.contains("line 2000 of a long file"), "…and the rest is not sent");
        // A narrow range still reads exactly what it names, past where the clip would have fallen.
        let narrow = run_str_replace_editor(&dir, "big.txt", "view", &serde_json::json!({ "view_range": [1900, 1902] }), &ObservedState::new()).expect("view range");
        assert!(narrow.contains("1900\tline 1900") && narrow.contains("1902\tline 1902"), "{narrow}");
        assert!(!narrow.contains("clipped"), "a range that fits is not clipped: {narrow}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_view_directory_lists_contents_recursively() {
        let dir = temp_dir("sre-view-dir");
        std::fs::create_dir_all(dir.join("docs/sub")).unwrap();
        std::fs::write(dir.join("docs/guide.md"), "g").unwrap();
        std::fs::write(dir.join("docs/readme.txt"), "r").unwrap();
        std::fs::write(dir.join("docs/sub/notes.txt"), "n").unwrap();
        std::fs::write(dir.join("docs/.hidden"), "h").unwrap();
        let out = run_str_replace_editor(&dir, "docs", "view", &serde_json::json!({}), &ObservedState::new()).expect("view dir");
        assert!(out.starts_with("Directory contents for "), "has header: {out}");
        assert!(out.contains("guide.md"), "lists level-1 file: {out}");
        assert!(out.contains("sub/notes.txt"), "lists nested file: {out}");
        assert!(!out.contains(".hidden"), "excludes hidden files: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_view_directory_respects_two_level_depth() {
        let dir = temp_dir("sre-view-depth");
        std::fs::create_dir_all(dir.join("docs/a/b")).unwrap();
        std::fs::write(dir.join("docs/top.md"), "t").unwrap();
        std::fs::write(dir.join("docs/a/mid.md"), "m").unwrap();
        std::fs::write(dir.join("docs/a/b/deep.md"), "d").unwrap();
        let out = run_str_replace_editor(&dir, "docs", "view", &serde_json::json!({}), &ObservedState::new()).expect("view dir");
        assert!(out.contains("top.md"), "lists level-1 file: {out}");
        assert!(out.contains("mid.md"), "lists level-2 file: {out}");
        assert!(!out.contains("deep.md"), "level-3 file is not listed: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_create_writes_new_file() {
        let dir = temp_dir("sre-create");
        let state = ObservedState::new();
        let out = run_str_replace_editor(&dir, "new.txt", "create", &serde_json::json!({ "file_text": "hello" }), &state).expect("create");
        assert!(out.contains("Created"), "create reports Created: {out}");
        assert_eq!(std::fs::read_to_string(dir.join("new.txt")).unwrap(), "hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_create_fails_when_file_exists() {
        let dir = temp_dir("sre-create-exists");
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        let state = ObservedState::new();
        let err = run_str_replace_editor(&dir, "f.txt", "create", &serde_json::json!({ "file_text": "y" }), &state).unwrap_err();
        assert!(err.as_content().contains("already exists"), "create on existing fails: {}", err.as_content());
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_create_fails_on_observed_existing_file() {
        let dir = temp_dir("sre-create-seen");
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt"); // agent read this file
        // A `create` never overwrites an existing file, observed or not.
        let err = run_str_replace_editor(&dir, "f.txt", "create", &serde_json::json!({ "file_text": "y" }), &state).unwrap_err();
        assert!(err.as_content().contains("already exists"), "create on observed existing fails: {}", err.as_content());
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_str_replace_replaces_unique_match() {
        let dir = temp_dir("sre-sr");
        std::fs::write(dir.join("f.txt"), "hello world").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        let out = run_str_replace_editor(&dir, "f.txt", "str_replace", &serde_json::json!({ "old_str": "hello", "new_str": "goodbye" }), &state)
            .expect("str_replace");
        assert!(out.contains("updated"), "str_replace reports updated: {out}");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "goodbye world");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_str_replace_requires_observation() {
        let dir = temp_dir("sre-sr-unseen");
        std::fs::write(dir.join("f.txt"), "hello world").unwrap();
        let state = ObservedState::new(); // never observed
        let err = run_str_replace_editor(&dir, "f.txt", "str_replace", &serde_json::json!({ "old_str": "hello", "new_str": "X" }), &state)
            .unwrap_err();
        assert!(err.as_content().contains("reading"), "unseen str_replace rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_str_replace_rejects_multiple_matches() {
        let dir = temp_dir("sre-sr-multi");
        std::fs::write(dir.join("f.txt"), "a a a").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        let err = run_str_replace_editor(&dir, "f.txt", "str_replace", &serde_json::json!({ "old_str": "a", "new_str": "b" }), &state)
            .unwrap_err();
        assert!(err.as_content().contains("occurrences"), "multiple matches rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_str_replace_rejects_stale_version() {
        let dir = temp_dir("sre-sr-stale");
        std::fs::write(dir.join("f.txt"), "hello world").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        std::fs::write(dir.join("f.txt"), "tampered").unwrap(); // external change
        let err = run_str_replace_editor(&dir, "f.txt", "str_replace", &serde_json::json!({ "old_str": "hello", "new_str": "X" }), &state)
            .unwrap_err();
        assert!(err.as_content().contains("since it was read"), "stale str_replace rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_insert_after_line() {
        let dir = temp_dir("sre-ins");
        std::fs::write(dir.join("f.txt"), "a\nb\nc").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        let out = run_str_replace_editor(&dir, "f.txt", "insert", &serde_json::json!({ "new_str": "X", "insert_line": 1 }), &state)
            .expect("insert");
        assert!(out.contains("Insert OK"), "insert reports: {out}");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "a\nX\nb\nc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_insert_beginning() {
        let dir = temp_dir("sre-ins0");
        std::fs::write(dir.join("f.txt"), "b\nc").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        run_str_replace_editor(&dir, "f.txt", "insert", &serde_json::json!({ "new_str": "A\n", "insert_line": 0 }), &state).expect("insert");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "A\nb\nc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_insert_into_empty_observed_file() {
        let dir = temp_dir("sre-ins-empty");
        std::fs::write(dir.join("f.txt"), "").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        run_str_replace_editor(&dir, "f.txt", "insert", &serde_json::json!({ "new_str": "content", "insert_line": 0 }), &state).expect("insert");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "content");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_insert_requires_observation() {
        let dir = temp_dir("sre-ins-unseen");
        std::fs::write(dir.join("f.txt"), "a\nb").unwrap();
        let state = ObservedState::new();
        let err = run_str_replace_editor(&dir, "f.txt", "insert", &serde_json::json!({ "new_str": "X", "insert_line": 0 }), &state).unwrap_err();
        assert!(err.as_content().contains("reading"), "unseen insert rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_insert_out_of_range() {
        let dir = temp_dir("sre-ins-oob");
        std::fs::write(dir.join("f.txt"), "a\nb").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        let err = run_str_replace_editor(&dir, "f.txt", "insert", &serde_json::json!({ "new_str": "X", "insert_line": 5 }), &state).unwrap_err();
        assert!(err.as_content().contains("out of range"), "insert out of range rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_insert_negative_line() {
        let dir = temp_dir("sre-ins-neg");
        std::fs::write(dir.join("f.txt"), "a").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        let err = run_str_replace_editor(&dir, "f.txt", "insert", &serde_json::json!({ "new_str": "X", "insert_line": -1 }), &state).unwrap_err();
        assert!(err.as_content().contains(">= 0"), "negative insert rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_unknown_command_errors() {
        let dir = temp_dir("sre-unknown");
        let err = run_str_replace_editor(&dir, "f.txt", "frobnicate", &serde_json::json!({ "path": "f.txt" }), &ObservedState::new()).unwrap_err();
        assert!(err.as_content().contains("unknown command"), "unknown command rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_create_missing_file_text_errors() {
        let dir = temp_dir("sre-create-nocontent");
        let err = run_str_replace_editor(&dir, "f.txt", "create", &serde_json::json!({ "path": "f.txt" }), &ObservedState::new()).unwrap_err();
        assert!(err.as_content().contains("file_text"), "create without file_text rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_str_replace_missing_old_str_errors() {
        let dir = temp_dir("sre-sr-noold");
        let state = ObservedState::new();
        let err = run_str_replace_editor(&dir, "f.txt", "str_replace", &serde_json::json!({ "new_str": "X" }), &state).unwrap_err();
        assert!(err.as_content().contains("old_str"), "str_replace without old_str rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_insert_missing_line_errors() {
        let dir = temp_dir("sre-ins-noline");
        std::fs::write(dir.join("f.txt"), "a").unwrap();
        let state = ObservedState::new();
        observe_present(&state, &dir, "f.txt");
        let err = run_str_replace_editor(&dir, "f.txt", "insert", &serde_json::json!({ "new_str": "X" }), &state).unwrap_err();
        assert!(err.as_content().contains("insert_line"), "insert without insert_line rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn str_replace_editor_view_bad_range_errors() {
        let dir = temp_dir("sre-view-badrange");
        std::fs::write(dir.join("f.txt"), "a\nb").unwrap();
        let err = run_str_replace_editor(&dir, "f.txt", "view", &serde_json::json!({ "view_range": [1, 2, 3] }), &ObservedState::new()).unwrap_err();
        assert!(err.as_content().contains("view_range"), "bad view_range rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- read_image -----------------------------------------------------------

    #[test]
    fn detect_image_format_identifies_supported_magic_bytes() {
        assert_eq!(detect_image_format(b"\x89PNG\r\n\x1a\nxyz"), Some(ImageFormat::Png));
        assert_eq!(detect_image_format(b"\xFF\xD8\xFF\xE0"), Some(ImageFormat::Jpeg));
        assert_eq!(detect_image_format(b"GIF87a!!!"), Some(ImageFormat::Gif));
        assert_eq!(detect_image_format(b"GIF89a!!!"), Some(ImageFormat::Gif));
        assert_eq!(detect_image_format(b"RIFF????WEBPtail"), Some(ImageFormat::Webp));
        // Too short to match anything.
        assert_eq!(detect_image_format(b"RI"), None);
        // A recognized prefix with the wrong WebP trailer is not accepted.
        assert_eq!(detect_image_format(b"RIFFxxxxxxxx"), None);
        assert_eq!(detect_image_format(b"not an image"), None);
    }

    #[test]
    fn run_read_image_returns_attachment_block_for_png() {
        let dir = temp_dir("img-png");
        std::fs::write(dir.join("logo.png"), b"\x89PNG\r\n\x1a\n\x00\x01\x02").unwrap();
        let out = run_read_image(&dir, "logo.png").expect("valid png");
        // Round-trips as JSON so the caller can parse it, and yields the structured
        // attachment block (spec §3.4): type, detected format, and the requested path.
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("attachment is json");
        assert_eq!(parsed["type"], serde_json::json!("image"));
        assert_eq!(parsed["format"], serde_json::json!("png"));
        assert_eq!(parsed["source"]["file_path"], serde_json::json!("logo.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_read_image_rejects_unsupported_format() {
        let dir = temp_dir("img-plain");
        std::fs::write(dir.join("notes.txt"), b"just some text").unwrap();
        let err = run_read_image(&dir, "notes.txt").unwrap_err();
        assert!(err.as_content().contains("not a supported image"), "unsupported format rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_read_image_rejects_files_over_the_byte_ceiling() {
        let dir = temp_dir("img-big");
        // Only the byte ceiling matters here (it is checked before magic bytes), so a
        // large blob of any content exercises the guard.
        std::fs::write(dir.join("huge.png"), vec![0u8; MAX_IMAGE_BYTES + 1]).unwrap();
        let err = run_read_image(&dir, "huge.png").unwrap_err();
        assert!(err.as_content().contains("too large"), "over-ceiling image rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_read_image_errors_on_missing_file() {
        let dir = temp_dir("img-missing");
        let err = run_read_image(&dir, "nope.png").unwrap_err();
        assert!(err.as_content().contains("No such file"), "missing image rejected: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The capability gate is enforced in the tool handler *before* any bytes are read,
    // so it is exercised by spawning the tool and awaiting it (ManagedTool: Future).

    #[tokio::test]
    async fn read_image_tool_refuses_when_route_has_no_vision_capability() {
        let dir = temp_dir("img-gate-denied");
        std::fs::write(dir.join("logo.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        // Resolver denies. Pointing at a real, valid image proves the gate fires *before*
        // the read — a post-read handler would have returned Ok instead of an error.
        let tool = read_image_tool(Arc::new(|_| false), test_policy(), test_homes());
        let managed = tool.spawn("call_img".to_string(), serde_json::json!({ "file_path": "logo.png" }), CallerContext::human_session("session-1").with_workspace_root(Some(dir.clone())));
        let err = managed.await.unwrap_err();
        assert!(err.as_content().contains("vision"), "vision-less route refused: {}", err.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_image_tool_reads_when_route_declares_vision_capability() {
        let dir = temp_dir("img-gate-allowed");
        std::fs::write(dir.join("logo.png"), b"\x89PNG\r\n\x1a\n\x00\x01").unwrap();
        let tool = read_image_tool(Arc::new(|sid| sid == "vision-model"), test_policy(), test_homes());
        let managed = tool.spawn("call_img".to_string(), serde_json::json!({ "file_path": "logo.png" }), CallerContext::human_session("vision-model").with_workspace_root(Some(dir.clone())));
        let out = managed.await.expect("vision-capable route allowed");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("attachment is json");
        assert_eq!(parsed["format"], serde_json::json!("png"), "allowed route returns attachment: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- The applied diff a mutation reports ------------------------------------

    #[test]
    fn applied_diffs_reports_only_the_changed_hunks_with_context() {
        let lines: Vec<String> = (1..=200).map(|i| format!("line {i}")).collect();
        let before = lines.join("\n");
        let after = lines
            .iter()
            .enumerate()
            .map(|(at, line)| if at == 9 || at == 149 { format!("{line} CHANGED") } else { line.clone() })
            .collect::<Vec<_>>()
            .join("\n");
        let meta = applied_diffs("src/app.ts", Some(&before), &after).expect("a change has hunks");
        let hunks = meta["diffs"].as_array().expect("diffs").clone();
        assert_eq!(hunks.len(), 2, "one hunk per applied change: {meta}");
        for hunk in &hunks {
            assert_eq!(hunk["path"], serde_json::json!("src/app.ts"));
            // Three context lines on each side of the change: the old and new sides are 3+1+3.
            let old = hunk["oldText"].as_str().expect("old side");
            let new = hunk["newText"].as_str().expect("new side");
            assert_eq!(old.split('\n').count(), 7, "{old}");
            assert_eq!(new.split('\n').count(), 7, "{new}");
        }
        // …and it is a fraction of the file, which is the point of the card.
        let card = serde_json::to_string(&meta).unwrap();
        assert!(card.len() * 2 < before.len(), "the card is far smaller than the file");
        assert!(!card.contains("line 80"), "untouched lines are not in the card");
    }

    #[test]
    fn applied_diffs_draws_a_create_as_added_lines_only() {
        let meta = applied_diffs("new.py", None, "one\ntwo\nthree").expect("a create");
        let hunk = &meta["diffs"][0];
        assert_eq!(hunk["oldText"], serde_json::Value::Null, "there was no file to remove: {meta}");
        assert_eq!(hunk["newText"], serde_json::json!("one\ntwo\nthree"));
    }

    #[test]
    fn applied_diffs_is_silent_when_nothing_changed() {
        assert!(applied_diffs("same.txt", Some("one\ntwo"), "one\ntwo").is_none());
    }

    // --- A write creates the directories it needs ------------------------------

    /// The `write` tool, ready to spawn, over `dir` as the workspace.
    fn write_tool(dir: &Path) -> (Tool, CallerContext) {
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), test_policy(), test_homes());
        let write = tools.into_iter().find(|t| t.name() == WRITE_FILE_TOOL_NAME).expect("write tool");
        (write, CallerContext::human_session("s1").with_workspace_root(Some(dir.to_path_buf())))
    }

    #[tokio::test]
    async fn write_creates_the_missing_parent_directories() {
        let dir = temp_dir("mkdir");
        let (write, caller) = write_tool(&dir);
        let out = write
            .spawn(
                "c1".to_string(),
                serde_json::json!({ "file_path": "src/api/routes.rs", "content": "fn main() {}" }),
                caller,
            )
            .await
            .expect("a nested path is created");
        assert!(out.contains("Created"), "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("src/api/routes.rs")).unwrap(), "fn main() {}");
        assert!(dir.join("src/api").is_dir(), "the directories exist");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_leaves_an_existing_directory_alone() {
        let dir = temp_dir("mkdir-existing");
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/keep.txt"), "keep").unwrap();
        let (write, caller) = write_tool(&dir);
        write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "a/b/f.txt", "content": "x" }), caller)
            .await
            .expect("write into an existing tree");
        assert_eq!(std::fs::read_to_string(dir.join("a/keep.txt")).unwrap(), "keep", "the sibling is untouched");
        assert!(dir.join("a/b/f.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_refuses_a_parent_that_is_a_file() {
        let dir = temp_dir("mkdir-file");
        std::fs::write(dir.join("blocked"), "not a directory").unwrap();
        let (write, caller) = write_tool(&dir);
        let err = write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "blocked/f.txt", "content": "x" }), caller)
            .await
            .expect_err("a file cannot be a parent");
        assert!(err.as_content().contains("not a directory"), "{}", err.as_content());
        assert_eq!(std::fs::read_to_string(dir.join("blocked")).unwrap(), "not a directory", "the file is untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_refuses_a_dangling_symlink_out_of_the_workspace() {
        // The trap the directory creation must not fall into: a link inside the workspace that
        // points outside. `resolve_existing_prefix` cannot see where a *dangling* link points, so
        // the policy check alone lets the path through — and `create_dir_all` would then create the
        // outside directory. The walk refuses it instead.
        let ws = temp_dir("mkdir-link-ws");
        let outside_parent = temp_dir("mkdir-link-outside");
        let outside = outside_parent.join("not-yet-there");
        std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
        let (write, caller) = write_tool(&ws);
        let err = write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "escape/deep/f.txt", "content": "x" }), caller)
            .await
            .expect_err("a dangling link out of the workspace is refused");
        assert!(err.as_content().contains("symbolic link"), "{}", err.as_content());
        assert!(!outside.exists(), "nothing was created behind the link");
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside_parent);
    }

    #[tokio::test]
    async fn write_refuses_a_symlink_to_an_existing_directory_outside() {
        let ws = temp_dir("mkdir-link2-ws");
        let outside = temp_dir("mkdir-link2-outside");
        std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
        let (write, caller) = write_tool(&ws);
        let err = write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "escape/f.txt", "content": "x" }), caller)
            .await
            .expect_err("a link to an outside directory is refused");
        assert!(err.as_content().contains("outside the session workspace"), "{}", err.as_content());
        assert!(!outside.join("f.txt").exists(), "the file was not written through the link");
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn write_follows_a_symlink_that_stays_inside_the_workspace() {
        // The counterpart: a link *inside* the workspace is a legitimate way to lay a project out,
        // and it must keep working.
        let ws = temp_dir("mkdir-inside-link");
        std::fs::create_dir_all(ws.join("real")).unwrap();
        std::os::unix::fs::symlink(ws.join("real"), ws.join("link")).unwrap();
        let (write, caller) = write_tool(&ws);
        write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "link/deep/f.txt", "content": "x" }), caller)
            .await
            .expect("an inside link is followed");
        assert!(ws.join("real/deep/f.txt").exists());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn a_parent_path_cannot_climb_out_of_the_workspace() {
        let parent = temp_dir("mkdir-dotdot");
        let ws = parent.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let (write, caller) = write_tool(&ws);
        let err = write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "../outside/new/f.txt", "content": "x" }), caller)
            .await
            .expect_err("a `..` escape is refused");
        assert!(err.as_content().contains("outside the session workspace"), "{}", err.as_content());
        assert!(!parent.join("outside").exists(), "nothing was created outside the workspace");
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn the_editor_create_command_creates_directories_too() {
        let dir = temp_dir("mkdir-editor");
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), test_policy(), test_homes());
        let editor = tools.into_iter().find(|t| t.name() == STR_REPLACE_EDITOR_TOOL_NAME).expect("editor");
        let caller = CallerContext::human_session("s1").with_workspace_root(Some(dir.clone()));
        editor
            .spawn(
                "c1".to_string(),
                serde_json::json!({ "command": "create", "file_path": "nested/dir/f.txt", "file_text": "hello" }),
                caller,
            )
            .await
            .expect("create makes the directories");
        assert_eq!(std::fs::read_to_string(dir.join("nested/dir/f.txt")).unwrap(), "hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Path policy (the in-process twin of the Landlock ruleset) -------------

    #[tokio::test]
    async fn the_path_policy_confines_writes_and_allow_lists_reads() {
        let ws = temp_dir("policy-ws");
        let outside = temp_dir("policy-outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("data.txt"), "hello").unwrap();

        // Allow-list mode (explicit, no blocks): outside reads are not granted.
        let policy = harness_sandbox::shared_policy(harness_sandbox::PathPolicy {
            blocked: vec![],
            allow_read: vec![],
            allow_list_only: true,
            ..Default::default()
        });
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), policy, test_homes());
        let write = tools.iter().find(|t| t.name() == WRITE_FILE_TOOL_NAME).unwrap();
        let read = tools.iter().find(|t| t.name() == READ_FILE_TOOL_NAME).unwrap();
        let caller = CallerContext::human_session("s1").with_workspace_root(Some(ws.clone()));

        // Inside the workspace: allowed.
        write
            .spawn("c1".to_string(), serde_json::json!({ "file_path": "inside.txt", "content": "x" }), caller.clone())
            .await
            .expect("an inside write is allowed");
        assert!(ws.join("inside.txt").exists());

        // Outside the workspace: the write is refused and the file is never created.
        let denied = write
            .spawn(
                "c2".to_string(),
                serde_json::json!({ "file_path": outside.join("escape.txt").to_string_lossy().into_owned(), "content": "x" }),
                caller.clone(),
            )
            .await
            .expect_err("an outside write is denied");
        assert!(denied.as_content().contains("outside the session workspace"), "{}", denied.as_content());
        assert!(!outside.join("escape.txt").exists(), "the outside file was not created");

        // An ungranted outside read is refused with the allow-list reason.
        let denied_read = read
            .spawn(
                "c3".to_string(),
                serde_json::json!({ "file_path": outside.join("data.txt").to_string_lossy().into_owned() }),
                caller.clone(),
            )
            .await
            .expect_err("an ungranted outside read is denied");
        assert!(denied_read.as_content().contains("outside-reads are allow-list only"), "{}", denied_read.as_content());

        // …unless the operator allows that path ("block /", allow the data dir).
        let allowed_policy = harness_sandbox::shared_policy(harness_sandbox::PathPolicy {
            blocked: vec![PathBuf::from("/")],
            allow_read: vec![outside.clone()],
            allow_list_only: false,
            ..Default::default()
        });
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), allowed_policy, test_homes());
        let read = tools.iter().find(|t| t.name() == READ_FILE_TOOL_NAME).unwrap();
        let out = read
            .spawn(
                "c4".to_string(),
                serde_json::json!({ "file_path": outside.join("data.txt").to_string_lossy().into_owned() }),
                caller,
            )
            .await
            .expect("an allowed read is permitted");
        assert!(out.contains("hello"), "the allowed read returns the content: {out}");

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// The **tools door** of the home rule: `read` (and its siblings, which share the gate) cannot open
    /// a user's home — the operator's own included — while the workspace that lives inside it is
    /// untouched.
    ///
    /// The sandbox covers the home for *commands* (`--empty-home`); this is the same statement for the
    /// agent's own file tools, which run in the harness process and are gated by the policy rather than
    /// by a mount. Both are needed for the requirement to hold: a home that the shell cannot read but
    /// `read` can is not private.
    #[tokio::test]
    async fn the_file_tools_cannot_read_a_users_home() {
        let _home = own_the_home();
        let home = std::env::temp_dir().join(format!("harness-tool-home-{}", std::process::id()));
        let ws = home.join("projects/checked-out");
        std::fs::create_dir_all(ws.join("src")).expect("a workspace under a home");
        std::fs::create_dir_all(home.join(".ssh")).expect("a key directory");
        std::fs::write(home.join(".ssh/id_ed25519"), b"a private key").expect("a key file");
        std::fs::write(home.join(".gitconfig"), b"[user]\n\tname = the operator\n").expect("a gitconfig");
        std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").expect("a workspace file");
        // SAFETY: one variable, set and removed inside this test (see the policy test's own note).
        let previous = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", &home) };

        let policy = harness_sandbox::shared_policy(harness_sandbox::PathPolicy::new());
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), policy, test_homes());
        let caller = CallerContext::human_session("sess-home").with_workspace_root(Some(ws.clone()));
        let read = tools.iter().find(|t| t.name() == READ_FILE_TOOL_NAME).expect("the read tool");

        for denied in [home.join(".ssh/id_ed25519"), home.join(".gitconfig")] {
            let out = read
                .spawn("c1".to_string(), serde_json::json!({ "file_path": denied.to_string_lossy().into_owned() }), caller.clone())
                .await;
            let message = match out {
                Ok(content) => panic!("{} was readable: {content}", denied.display()),
                Err(err) => err.to_string(),
            };
            assert!(message.contains("blocked"), "a home is refused as blocked: {message}");
        }
        // The workspace inside the home is unaffected: the agent works where it was pointed.
        let ok = read
            .spawn("c2".to_string(), serde_json::json!({ "file_path": ws.join("src/main.rs").to_string_lossy().into_owned() }), caller.clone())
            .await
            .expect("the workspace is readable");
        assert!(ok.contains("fn main"), "the workspace file comes back: {ok}");

        // **An allowed path inside the home is readable, and only it.** The operator's *Allowed paths*
        // list is how a work tree under a home stays reachable while the documents and keys beside it
        // stay closed — `allow_read` re-includes exactly the subtree it names, and the built-in home
        // rule still covers the rest (`path-restrictions.yml`, the *Path restrictions* tab).
        let shared = home.join("projects/shared");
        std::fs::create_dir_all(&shared).expect("an allowed directory inside the home");
        std::fs::write(shared.join("notes.md"), "shared notes\n").expect("a file in it");
        let allowed = harness_sandbox::shared_policy(harness_sandbox::PathPolicy {
            allow_read: vec![shared.clone()],
            ..harness_sandbox::PathPolicy::new()
        });
        let allowed_tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), allowed, test_homes());
        let allowed_read = allowed_tools.iter().find(|t| t.name() == READ_FILE_TOOL_NAME).expect("the read tool");
        let open = allowed_read
            .spawn("c3".to_string(), serde_json::json!({ "file_path": shared.join("notes.md").to_string_lossy().into_owned() }), caller.clone())
            .await
            .expect("an allowed path inside a home is readable");
        assert!(open.contains("shared notes"), "the allowed file comes back: {open}");
        for still_closed in [home.join(".ssh/id_ed25519"), home.join(".gitconfig")] {
            let refused = allowed_read
                .spawn("c4".to_string(), serde_json::json!({ "file_path": still_closed.to_string_lossy().into_owned() }), caller.clone())
                .await
                .expect_err("the rest of the home stays closed");
            assert!(refused.to_string().contains("blocked"), "a home is refused as blocked: {refused}");
        }

        match previous {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The other side of the pair, and the whole of `specs/full-access-specs.md` §2.8: for a workspace
    /// that runs as the operator the built-in home rule is lifted, the operator's **own**
    /// `path-restrictions.yml` still refuses, and read-before-write still applies — it is the agent's
    /// discipline, not a boundary, and full access does not make blind edits a good idea.
    #[tokio::test]
    async fn full_access_lifts_the_home_rule_and_keeps_the_operators_rules_and_read_before_write() {
        let _home = own_the_home();
        let home = std::env::temp_dir().join(format!("harness-full-access-home-{}", std::process::id()));
        let ws = home.join("projects/checked-out");
        std::fs::create_dir_all(&ws).expect("a workspace under a home");
        std::fs::create_dir_all(home.join(".ssh")).expect("a key directory");
        std::fs::write(home.join(".ssh/id_ed25519"), b"a private key").expect("a key file");
        std::fs::write(ws.join("notes.txt"), "an existing file\n").expect("a workspace file");
        // Outside the workspace on purpose: the workspace is never denied (it is the agent's own area),
        // so a block only means anything outside it — which is exactly where the home rule lives too.
        let blocked = home.join("sealed");
        std::fs::create_dir_all(&blocked).expect("the operator's blocked directory");
        std::fs::write(blocked.join("plan.txt"), "the operator's own rule\n").expect("a blocked file");
        // SAFETY: one variable, set and removed inside this test (see `the_file_tools_cannot_read_a_users_home`).
        let previous = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", &home) };

        // The operator's document, exactly as written — plus a block, which a full-access workspace
        // keeps (`§2.8`). It is the **policy** that carries the block; the homes rule is the resolver's.
        let policy = harness_sandbox::shared_policy(harness_sandbox::PathPolicy {
            blocked: vec![blocked.clone()],
            ..harness_sandbox::PathPolicy::new()
        });
        let full_access: PrivateHomesResolver = Arc::new(|_| false);
        let tools = filesystem_tools(FileSystemState::new(), Arc::new(|_| true), policy, full_access);
        let caller = CallerContext::human_session("sess-full").with_workspace_root(Some(ws.clone()));
        let tool = |name: &str| tools.iter().find(|t| t.name() == name).expect("the tool").clone();
        let read = tool(READ_FILE_TOOL_NAME);
        let write = tool(WRITE_FILE_TOOL_NAME);

        // The operator's home is simply the agent's home now: full access is exactly that (`§6`).
        let key = read
            .spawn("c1".to_string(), serde_json::json!({ "file_path": home.join(".ssh/id_ed25519").to_string_lossy().into_owned() }), caller.clone())
            .await
            .expect("the home is readable with full access");
        assert!(key.contains("a private key"), "{key}");

        // …but the operator's own `path-restrictions.yml` is not the sandbox's rule and stays in force.
        let refused = read
            .spawn("c2".to_string(), serde_json::json!({ "file_path": blocked.join("plan.txt").to_string_lossy().into_owned() }), caller.clone())
            .await
            .expect_err("a blocked path is still refused");
        assert!(refused.to_string().contains("blocked"), "{refused}");

        // …and read-before-write is unchanged: overwriting a file nobody has read is refused.
        let unwritten = write
            .spawn("c3".to_string(), serde_json::json!({ "file_path": "notes.txt", "content": "blind" }), caller.clone())
            .await
            .expect_err("an unread file cannot be overwritten");
        assert!(unwritten.to_string().contains("read it first"), "{unwritten}");
        let _ = read
            .spawn("c4".to_string(), serde_json::json!({ "file_path": "notes.txt" }), caller.clone())
            .await
            .expect("the read that unlocks it");
        write
            .spawn("c5".to_string(), serde_json::json!({ "file_path": "notes.txt", "content": "read first, then written\n" }), caller)
            .await
            .expect("after a read the write goes through");
        assert_eq!(std::fs::read_to_string(ws.join("notes.txt")).unwrap(), "read first, then written\n");

        match previous {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}
