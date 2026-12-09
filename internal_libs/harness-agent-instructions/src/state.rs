//! Per-session state: the version cache and the touch-driven reconciler.
//!
//! There is no filesystem watcher. The agent's own structured file tools
//! (`read`/`write`/`edit`) bubble the paths they touched; before the next step the
//! reconciler probes the candidate slots in the directories crossed between the
//! working directory and those paths and turns the differences against its cache
//! into `set` / `replace` / `remove` deltas.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::discovery::{digest, discover, relative_display, Discovery};
use crate::render::{render_baseline, render_changes, Change, ChangeAction};
use crate::source::FileSource;
use crate::InstructionsConfig;

/// What the session last saw for one candidate slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedFile {
    /// The path shown to the model.
    pub display: String,
    /// The directory the instructions apply to.
    pub dir_display: String,
    /// The trimmed-content digest that was rendered.
    pub digest: String,
}

/// The instruction state of one session: the discovered baseline plus the version
/// cache the tool touches are diffed against.
pub struct InstructionState {
    config: InstructionsConfig,
    source: Box<dyn FileSource>,
    cwd: PathBuf,
    project_root: PathBuf,
    root_display: String,
    identity: String,
    identity_json: String,
    tracked: BTreeMap<String, TrackedFile>,
    touched: Vec<PathBuf>,
}

impl std::fmt::Debug for InstructionState {
    /// A compact view: the identity, the resolved roots, and the tracked slots —
    /// the injected [`FileSource`] is deliberately not part of it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstructionState")
            .field("identity", &self.identity)
            .field("cwd", &self.cwd)
            .field("project_root", &self.project_root)
            .field("tracked", &self.tracked.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl InstructionState {
    /// Discover the baseline for `root` and seed the version cache.
    pub fn load(root: impl Into<PathBuf>, config: InstructionsConfig, source: Box<dyn FileSource>) -> Self {
        let root = root.into();
        let discovery = discover(&root, &config, source.as_ref());
        let identity = discovery.identity(&config);
        let identity_json = discovery.identity_json(&config);
        let tracked = discovery
            .files
            .iter()
            .map(|file| {
                (
                    file.scope_key.clone(),
                    TrackedFile {
                        display: file.display.clone(),
                        dir_display: file.dir_display.clone(),
                        digest: file.digest.clone(),
                    },
                )
            })
            .collect();
        InstructionState {
            config,
            source,
            cwd: discovery.cwd,
            project_root: discovery.project_root,
            root_display: discovery.root_display,
            identity,
            identity_json,
            tracked,
            touched: Vec::new(),
        }
    }

    /// The runtime's `baselineIdentity` hash (what a durable baseline carries).
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// The `baselineIdentity` JSON the hash was computed from.
    pub fn identity_json(&self) -> &str {
        &self.identity_json
    }

    /// The session's working directory (the specific end of the ancestor chain).
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The resolved project root (or `cwd` when no marker was found).
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The project root relative to the working directory (`"."` when equal).
    pub fn root_display(&self) -> &str {
        &self.root_display
    }

    /// The slots the session currently has loaded.
    pub fn tracked(&self) -> &BTreeMap<String, TrackedFile> {
        &self.tracked
    }

    /// Render the baseline message from a **fresh** discovery pass, or `None` when
    /// there is nothing to inject. `replacement` marks it as replacing an earlier,
    /// incompatible baseline.
    pub fn baseline_message(&self, replacement: bool) -> Option<String> {
        let discovery = self.discover();
        render_baseline(&discovery, &self.config, replacement).map(|rendered| rendered.text)
    }

    /// Record a path the agent's file tools touched. Relative paths resolve
    /// against the session's working directory.
    pub fn touch(&mut self, path: impl Into<PathBuf>) {
        let path = path.into();
        let absolute = if path.is_absolute() { path } else { self.cwd.join(path) };
        self.touched.push(absolute);
    }

    /// The touched paths not yet reconciled.
    pub fn pending_touches(&self) -> &[PathBuf] {
        &self.touched
    }

    /// Probe the crossed directories and render the accumulated deltas, if any.
    ///
    /// A no-op returns `None`, so an unchanged instruction file costs no tokens.
    pub fn reconcile(&mut self) -> Option<String> {
        let touched = std::mem::take(&mut self.touched);
        if touched.is_empty() {
            return None;
        }

        // Snapshot the probe order so the cache can be mutated while iterating.
        let names: Vec<String> = self
            .config
            .instruction_file_candidates
            .iter()
            .chain(self.config.local_instruction_file_candidates.iter())
            .cloned()
            .collect();
        let mut changes: Vec<Change> = Vec::new();
        for dir in self.crossed_directories(&touched) {
            let dir_display = self.display_for_dir(&dir);
            for name in &names {
                if let Some(change) = self.reconcile_slot(&dir, &dir_display, name) {
                    changes.push(change);
                }
            }
        }
        render_changes(&changes)
    }

    // --- internals -----------------------------------------------------------

    fn discover(&self) -> Discovery {
        discover(&self.cwd, &self.config, self.source.as_ref())
    }

    /// The directory set a set of touches can affect: the directories strictly
    /// between `cwd` and each touched file, plus the touched file's own directory
    /// when it is itself an instruction candidate (so editing a root `AGENTS.md`
    /// still reacts).
    fn crossed_directories(&self, touched: &[PathBuf]) -> BTreeSet<PathBuf> {
        let mut dirs = BTreeSet::new();
        for path in touched {
            let Some(parent) = path.parent() else { continue };
            let parent = parent.to_path_buf();
            let is_candidate = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| self.is_candidate_name(name))
                .unwrap_or(false);
            if is_candidate && parent.starts_with(&self.project_root) {
                dirs.insert(parent.clone());
            }
            // Walk up from the touched directory to (but not including) cwd; each
            // step is a directory the agent crossed on its way to the file.
            let mut current = parent.clone();
            while current != self.cwd && current.starts_with(&self.cwd) {
                dirs.insert(current.clone());
                match current.parent() {
                    Some(next) if next != current => current = next.to_path_buf(),
                    _ => break,
                }
            }
        }
        dirs
    }

    fn is_candidate_name(&self, name: &str) -> bool {
        self.config.instruction_file_candidates.iter().any(|c| c == name)
            || self.config.local_instruction_file_candidates.iter().any(|c| c == name)
    }

    fn display_for_dir(&self, dir: &Path) -> String {
        relative_display(&self.project_root, dir)
    }

    /// Diff one candidate slot against the cache and, when it changed, update the
    /// cache and return the delta.
    fn reconcile_slot(&mut self, dir: &Path, dir_display: &str, name: &str) -> Option<Change> {
        let scope_key = format!("{dir_display}\0{name}");
        let display = if dir_display.is_empty() {
            name.to_string()
        } else {
            format!("{dir_display}/{name}")
        };
        let path = dir.join(name);
        let content = self
            .source
            .read(&path)
            .filter(|content| !content.trim().is_empty() && content.len() <= self.config.max_source_bytes);

        match (self.tracked.get(&scope_key).cloned(), content) {
            (None, Some(content)) => {
                let digest = digest(&content);
                self.tracked.insert(
                    scope_key.clone(),
                    TrackedFile { display: display.clone(), dir_display: dir_display.to_string(), digest: digest.clone() },
                );
                Some(Change {
                    action: ChangeAction::Set,
                    scope_key,
                    display,
                    dir_display: dir_display.to_string(),
                    digest: Some(digest),
                    content: Some(content),
                })
            }
            (Some(previous), Some(content)) => {
                let digest = digest(&content);
                if previous.digest == digest {
                    return None;
                }
                self.tracked.insert(
                    scope_key.clone(),
                    TrackedFile { display: display.clone(), dir_display: dir_display.to_string(), digest: digest.clone() },
                );
                Some(Change {
                    action: ChangeAction::Replace,
                    scope_key,
                    display,
                    dir_display: dir_display.to_string(),
                    digest: Some(digest),
                    content: Some(content),
                })
            }
            (Some(previous), None) => {
                self.tracked.remove(&scope_key);
                Some(Change {
                    action: ChangeAction::Remove,
                    scope_key,
                    display: previous.display,
                    dir_display: previous.dir_display,
                    digest: None,
                    content: None,
                })
            }
            (None, None) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::StubSource;

    fn config() -> InstructionsConfig {
        InstructionsConfig::default().without_user_home()
    }

    fn state(source: StubSource) -> InstructionState {
        InstructionState::load("/work/proj/packages/server", config(), Box::new(source))
    }

    #[test]
    fn a_touched_nested_file_is_discovered_and_reported_as_a_set() {
        let mut source = crate::test_support::project().file("/work/proj/AGENTS.md", "# root");
        let mut state = state(source.clone());

        // No touch: nothing to say.
        assert!(state.reconcile().is_none());

        // The agent reads a file in a deeper directory that carries its own
        // AGENTS.md: the crossed directory is discovered and reported as a `set`.
        source.write("/work/proj/packages/server/src/AGENTS.md", "# Server Instructions");
        state.source = Box::new(source);
        state.touch("/work/proj/packages/server/src/main.rs");
        let delta = state.reconcile().expect("a delta message");
        assert!(delta.contains("Additional instructions from: packages/server/src/AGENTS.md"));
        assert!(delta.contains("# Server Instructions"));
        assert!(state.tracked().contains_key("packages/server/src\0AGENTS.md"));

        // A second reconcile with no further touches is a no-op.
        assert!(state.reconcile().is_none());
    }

    #[test]
    fn a_changed_file_is_replaced_and_a_deleted_one_removed() {
        let mut source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", "# original")
            .file("/work/proj/packages/CLAUDE.md", "# packages");
        // Work from `packages/`, so both the root file (above) and the overlay
        // (the cwd) are part of the loaded baseline.
        let mut state = InstructionState::load("/work/proj/packages", config(), Box::new(source.clone()));

        source.write("/work/proj/AGENTS.md", "# updated");
        source.delete("/work/proj/packages/CLAUDE.md");
        state.source = Box::new(source);
        state.touch("/work/proj/AGENTS.md");
        state.touch("/work/proj/packages/CLAUDE.md");

        let delta = state.reconcile().expect("a delta message");
        assert!(delta.contains("Updated instructions from: AGENTS.md"));
        assert!(delta.contains("# updated"));
        assert!(delta.contains("Instructions removed: packages/CLAUDE.md"));
        assert!(!state.tracked().contains_key("packages\0CLAUDE.md"));
    }

    #[test]
    fn an_unchanged_file_produces_no_message() {
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", "# same");
        let mut state = InstructionState::load("/work/proj", config(), Box::new(source.clone()));
        state.touch("/work/proj/AGENTS.md");
        assert!(state.reconcile().is_none());
    }

    #[test]
    fn touching_a_path_outside_the_working_directory_is_a_no_op() {
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", "# root")
            .file("/elsewhere/AGENTS.md", "# other");
        let mut state = state(source);
        state.touch("/elsewhere/AGENTS.md");
        state.touch("/work/proj/AGENTS.md"); // above the cwd, not an edit of a candidate
        assert!(state.reconcile().is_none());
    }

    #[test]
    fn editing_an_instruction_file_in_the_working_directory_still_reacts() {
        let mut source = crate::test_support::project().file("/work/proj/packages/server/AGENTS.md", "# first");
        let mut state = state(source.clone());
        source.write("/work/proj/packages/server/AGENTS.md", "# second");
        state.source = Box::new(source);
        // The touched file *is* the candidate, so its own directory is reconciled
        // even though it is the cwd (which the crossed-directory walk excludes).
        state.touch("/work/proj/packages/server/AGENTS.md");
        let delta = state.reconcile().expect("a delta message");
        assert!(delta.contains("Updated instructions from: packages/server/AGENTS.md"));
        assert!(delta.contains("# second"));
    }

    #[test]
    fn relative_touches_resolve_against_the_working_directory() {
        let mut source = crate::test_support::project();
        let mut state = state(source.clone());
        source.write("/work/proj/packages/server/nested/AGENTS.md", "# nested");
        state.source = Box::new(source);
        state.touch("nested/README.md");
        let delta = state.reconcile().expect("a delta message");
        assert!(delta.contains("Additional instructions from: packages/server/nested/AGENTS.md"));
    }

    #[test]
    fn same_named_files_in_different_directories_keep_separate_slots() {
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", "# root")
            .file("/work/proj/packages/server/AGENTS.md", "# server");
        let state = state(source);
        assert!(state.tracked().contains_key("\0AGENTS.md"));
        assert!(state.tracked().contains_key("packages/server\0AGENTS.md"));
    }

    #[test]
    fn the_baseline_message_carries_the_identity_and_honours_the_policy() {
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", "# root");
        let state = state(source.clone());
        let baseline = state.baseline_message(false).expect("a baseline");
        assert_eq!(crate::is_baseline_message(&baseline), Some(state.identity().to_string()));
        assert_eq!(state.root_display(), "packages/server");
        assert_eq!(state.project_root(), Path::new("/work/proj"));
        assert_eq!(state.cwd(), Path::new("/work/proj/packages/server"));

        let replacement = state.baseline_message(true).expect("a replacement baseline");
        assert!(replacement.contains("replaces all earlier workspace instruction baselines"));

        // The identity JSON records the policy, so a budget change is detectable.
        assert!(state.identity_json().contains("\"maxBytes\":65536"));
    }

    #[test]
    fn a_bigger_per_file_cap_lets_an_oversized_file_through() {
        // The default cap ignores the file; a raised cap loads it.
        let big = "z".repeat(2048);
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", &big);
        let strict = InstructionsConfig { max_source_bytes: 1024, ..config() };
        let lenient = InstructionsConfig { max_source_bytes: 4096, ..config() };
        let strict_state = InstructionState::load("/work/proj", strict, Box::new(source.clone()));
        let lenient_state = InstructionState::load("/work/proj", lenient, Box::new(source));
        assert!(strict_state.tracked().is_empty());
        assert_eq!(lenient_state.tracked().len(), 1);
    }
}
