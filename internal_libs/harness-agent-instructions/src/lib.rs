//! # harness-agent-instructions
//!
//! Repository instruction files (`AGENTS.md`, `CLAUDE.md`, their `.local`
//! overlays) as **durable, sourced, byte-budgeted conversation context**.
//!
//! Nothing here is hardcoded into the system prompt and nothing is fetched by the
//! model: the harness discovers the applicable files, renders them inside a
//! protective `<system-reminder>` frame, and injects the result as ordinary user
//! messages that live on the event-sourced session log — so they survive a reload,
//! replay identically, and keep the prompt prefix stable for the provider's cache.
//!
//! The capability is four cooperating pieces:
//!
//! - **discovery** ([`discovery`]) — the user-global file plus the ancestor chain
//!   from the project root (the nearest ancestor holding a marker like `.git`) down
//!   to the session's working directory, broad to specific;
//! - **deduplication** — candidates whose *whitespace-trimmed* SHA-1 matches a file
//!   already collected are collapsed (see [`digest`]);
//! - **rendering** ([`render`]) — a strict byte budget that omits broader files
//!   before truncating the most specific one (never through a UTF-8 sequence), with
//!   an accounting header, and the nested/updated/removed frames;
//! - **reconciliation** ([`state`]) — a per-session version cache driven by the files
//!   the agent actually touched through `read`/`write`/`edit`, not by a filesystem
//!   watcher. The next pre-step probes the crossed directories and emits only the
//!   set/replace/remove deltas.
//!
//! [`state::InstructionState`] is the facade the harness holds per session; the
//! caller appends the rendered messages to its own log, which keeps this crate free
//! of any session or server dependency.
//!
//! ```no_run
//! use harness_agent_instructions::{FileSystem, InstructionState, InstructionsConfig};
//!
//! let config = InstructionsConfig { user_home: None, ..InstructionsConfig::default() };
//! let mut state = InstructionState::load("/work/project", config, Box::new(FileSystem));
//! // Engine: inject the baseline before the first turn (and again if it is lost).
//! let baseline = state.baseline_message(false);
//! // Engine: the agent touched a nested file — reconcile before the next step.
//! state.touch("/work/project/packages/server/src/main.rs");
//! let delta = state.reconcile();
//! ```

pub mod discovery;
pub mod render;
pub mod source;
pub mod state;

use std::path::PathBuf;

pub use discovery::{digest, discover, CandidateFile, Discovery, PROJECT_ROOT_MARKERS, BASE_CANDIDATES, LOCAL_CANDIDATES};
pub use render::{
    is_baseline_message, is_instruction_message, render_baseline, render_changes, Change, ChangeAction,
    Rendered, BASELINE_MARKER, SYSTEM_REMINDER_CLOSE, SYSTEM_REMINDER_OPEN,
};
pub use source::{FileSource, FileSystem};
pub use state::{InstructionState, TrackedFile};

/// The default total byte budget for a rendered instruction message (64 KiB).
pub const DEFAULT_MAX_BYTES: usize = 65_536;

/// The default per-file read cap: a larger file is ignored as an instruction
/// (1 MiB).
pub const DEFAULT_MAX_SOURCE_BYTES: usize = 1_048_576;

/// The deployment's instruction-injection settings (spec §7).
///
/// `max_bytes` is the budget for one rendered baseline or delta message. The rest
/// mirror the spec's defaults and exist so a deployment (or a test) can pin the
/// policy without touching the discovery code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionsConfig {
    /// Total UTF-8 byte budget for one rendered instruction message.
    pub max_bytes: usize,
    /// Maximum bytes read from any individual instruction file before ignoring it.
    pub max_source_bytes: usize,
    /// Directory names that mark the repository project root.
    pub project_root_markers: Vec<String>,
    /// Base candidate file names, in probe order.
    pub instruction_file_candidates: Vec<String>,
    /// Local overlay candidate file names, loaded after the base candidates.
    pub local_instruction_file_candidates: Vec<String>,
    /// The directory holding a user-global `AGENTS.md` (`.config/` is probed first).
    pub user_home: Option<PathBuf>,
}

impl Default for InstructionsConfig {
    fn default() -> Self {
        InstructionsConfig {
            max_bytes: DEFAULT_MAX_BYTES,
            max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
            project_root_markers: PROJECT_ROOT_MARKERS.iter().map(|m| (*m).to_string()).collect(),
            instruction_file_candidates: BASE_CANDIDATES.iter().map(|c| (*c).to_string()).collect(),
            local_instruction_file_candidates: LOCAL_CANDIDATES.iter().map(|c| (*c).to_string()).collect(),
            user_home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }
}

impl InstructionsConfig {
    /// The same policy with the user-global file disabled — the deterministic shape
    /// tests and headless deployments use.
    pub fn without_user_home(mut self) -> Self {
        self.user_home = None;
        self
    }

    /// Override the total byte budget.
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};

    use crate::source::FileSource;

    /// An in-memory filesystem for the discovery / render / reconciliation tests:
    /// absolute path → content, plus the directories that exist.
    #[derive(Default, Clone)]
    pub struct StubSource {
        pub files: HashMap<PathBuf, String>,
        pub dirs: HashSet<PathBuf>,
    }

    impl StubSource {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn file(mut self, path: &str, content: &str) -> Self {
            self.files.insert(PathBuf::from(path), content.to_string());
            self
        }

        pub fn dir(mut self, path: &str) -> Self {
            self.dirs.insert(PathBuf::from(path));
            self
        }

        pub fn write(&mut self, path: &str, content: &str) {
            self.files.insert(PathBuf::from(path), content.to_string());
        }

        pub fn delete(&mut self, path: &str) {
            self.files.remove(&PathBuf::from(path));
        }
    }

    impl FileSource for StubSource {
        fn read(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }

        fn exists(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.dirs.contains(path)
        }
    }

    /// The usual fixture: `/work/proj` is the repository root, `/work/proj/packages/server`
    /// the working directory.
    pub fn project() -> StubSource {
        StubSource::new()
            .dir("/work")
            .dir("/work/proj")
            .dir("/work/proj/.git")
            .dir("/work/proj/packages")
            .dir("/work/proj/packages/server")
    }
}
