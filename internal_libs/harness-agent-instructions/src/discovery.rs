//! Discovery: the user-global file plus the project-root → cwd ancestor chain.
//!
//! The walk is **broad to specific**: the user-global file first, then every
//! directory from the project root (the nearest ancestor carrying a marker such as
//! `.git`) down to the session's working directory, probing the base candidates and
//! then their `.local` overlays. Candidates whose whitespace-trimmed content is
//! identical to one already collected are collapsed, so the same instructions are
//! never rendered twice.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};

use crate::source::FileSource;
use crate::InstructionsConfig;

/// Directory entries that mark the repository project root.
pub const PROJECT_ROOT_MARKERS: &[&str] = &[".git"];

/// Base instruction file names, in probe order.
pub const BASE_CANDIDATES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// Local overlay names, probed after the base candidates in the same directory.
pub const LOCAL_CANDIDATES: &[&str] = &["AGENTS.local.md", "CLAUDE.local.md"];

/// The whitespace-trimmed SHA-1 digest (hex) of a candidate's content.
///
/// Trimming before hashing is what makes `AGENTS.md` and a `CLAUDE.md` copy with a
/// different trailing newline deduplicate, and what makes an otherwise-identical
/// rewrite a no-op.
pub fn digest(text: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(text.trim().as_bytes());
    format!("{:x}", hasher.finalize())
}

/// One discovered instruction file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateFile {
    /// Stable identity of the slot: `directory + "\0" + file name`.
    pub scope_key: String,
    /// The path shown to the model (`AGENTS.md`, `packages/server/CLAUDE.md`,
    /// `~/.config/AGENTS.md`).
    pub display: String,
    /// The directory shown in the "applies to work under …" line (`""` for the
    /// project root, `packages/server`, `~/.config`, `~`).
    pub dir_display: String,
    /// The absolute path on disk.
    pub path: PathBuf,
    /// The file's content, exactly as read.
    pub content: String,
    /// [`digest`] of the content.
    pub digest: String,
}

/// The result of one discovery pass: the resolved root plus the ordered candidates.
#[derive(Debug, Clone)]
pub struct Discovery {
    /// The canonicalized working directory the walk started from.
    pub cwd: PathBuf,
    /// The nearest marked ancestor (or `cwd` when no marker was found).
    pub project_root: PathBuf,
    /// `project_root` relative to `cwd` (`.` when they are the same directory).
    pub root_display: String,
    /// The candidates, broad (user-global / project root) to specific (cwd).
    pub files: Vec<CandidateFile>,
}

impl Discovery {
    /// The `baselineIdentity` JSON (spec §6.3): everything that, when changed, makes
    /// an already-injected baseline incompatible.
    pub fn identity_json(&self, config: &InstructionsConfig) -> String {
        serde_json::json!({
            "projectRoot": self.root_display,
            "projectRootMarkers": config.project_root_markers,
            "maxBytes": config.max_bytes,
            "instructionFileCandidates": config.instruction_file_candidates,
            "localInstructionFileCandidates": config.local_instruction_file_candidates,
        })
        .to_string()
    }

    /// The hex SHA-1 of [`Discovery::identity_json`], as stored in the message.
    pub fn identity(&self, config: &InstructionsConfig) -> String {
        let mut hasher = Sha1::new();
        hasher.update(self.identity_json(config).as_bytes());
        format!("{:x}", hasher.finalize())
    }
}

/// Canonicalize `path`, falling back to the path as given when it cannot be
/// resolved (a missing directory, an in-memory test tree).
pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Walk upward from `cwd` to the nearest ancestor carrying one of `markers`.
///
/// `cwd` itself is returned when the filesystem root is reached without a match, so
/// a plain directory (no repository) simply scopes the user-global file plus that
/// directory's own candidates.
pub fn find_project_root(cwd: &Path, markers: &[String], source: &dyn FileSource) -> PathBuf {
    let mut current = cwd.to_path_buf();
    loop {
        if markers.iter().any(|marker| source.path_exists(&current.join(marker))) {
            return current;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return cwd.to_path_buf(),
        }
    }
}

/// Discover the applicable instruction files for `cwd`.
pub fn discover(cwd: &Path, config: &InstructionsConfig, source: &dyn FileSource) -> Discovery {
    let cwd = canonical(cwd);
    let project_root = find_project_root(&cwd, &config.project_root_markers, source);
    let root_display = {
        let relative = relative_display(&project_root, &cwd);
        if relative.is_empty() { ".".to_string() } else { relative }
    };

    let mut files: Vec<CandidateFile> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. The user-global scope: `~/.config/AGENTS.md`, then `~/AGENTS.md`.
    if let Some(home) = &config.user_home {
        for (dir, dir_display) in [(home.join(".config"), "~/.config".to_string()), (home.clone(), "~".to_string())] {
            collect_dir(&dir, &dir_display, &config.instruction_file_candidates, config, source, &mut files, &mut seen);
            collect_dir(&dir, &dir_display, &config.local_instruction_file_candidates, config, source, &mut files, &mut seen);
        }
    }

    // 2. Project root down to cwd, broad to specific.
    for dir in root_to_cwd(&project_root, &cwd) {
        let dir_display = relative_display(&project_root, &dir);
        collect_dir(&dir, &dir_display, &config.instruction_file_candidates, config, source, &mut files, &mut seen);
        collect_dir(&dir, &dir_display, &config.local_instruction_file_candidates, config, source, &mut files, &mut seen);
    }

    Discovery { cwd, project_root, root_display, files }
}

/// The ancestor chain from `root` down to `cwd` (inclusive on both ends), or just
/// `cwd` when `cwd` is not actually under `root`.
pub fn root_to_cwd(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let Ok(relative) = cwd.strip_prefix(root) else {
        return vec![cwd.to_path_buf()];
    };
    let mut dirs = vec![root.to_path_buf()];
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current = current.join(component);
        dirs.push(current.clone());
    }
    dirs
}

/// `path` relative to `base` as a display string (`""` when they are equal,
/// `.` for a `Discovery::root_display`).
pub fn relative_display(base: &Path, path: &Path) -> String {
    if base == path {
        return String::new();
    }
    path.strip_prefix(base)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

fn collect_dir(
    dir: &Path,
    dir_display: &str,
    candidates: &[String],
    config: &InstructionsConfig,
    source: &dyn FileSource,
    files: &mut Vec<CandidateFile>,
    seen: &mut HashSet<String>,
) {
    for name in candidates {
        let path = dir.join(name);
        if !source.exists(&path) {
            continue;
        }
        let Some(content) = source.read(&path) else { continue };
        if content.trim().is_empty() {
            continue;
        }
        if content.len() > config.max_source_bytes {
            harness_log::warn(
                "harness-agent-instructions",
                format!(
                    "ignoring {} ({} bytes exceeds the {} byte per-file cap)",
                    path.display(),
                    content.len(),
                    config.max_source_bytes
                ),
            );
            continue;
        }
        let digest = digest(&content);
        if !seen.insert(digest.clone()) {
            continue;
        }
        let display = if dir_display.is_empty() {
            (*name).to_string()
        } else {
            format!("{dir_display}/{name}")
        };
        files.push(CandidateFile {
            scope_key: format!("{dir_display}\0{name}"),
            display,
            dir_display: dir_display.to_string(),
            path,
            content,
            digest,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::StubSource;

    fn config() -> InstructionsConfig {
        InstructionsConfig::default().without_user_home()
    }

    #[test]
    fn walks_from_the_project_root_down_to_the_working_directory() {
        let source = crate::test_support::project()
            .file("/work/AGENTS.md", "above the root — ignored")
            .file("/work/proj/AGENTS.md", "# root")
            .file("/work/proj/packages/CLAUDE.md", "# packages")
            .file("/work/proj/packages/server/AGENTS.local.md", "# server local");
        let discovery = discover(Path::new("/work/proj/packages/server"), &config(), &source);

        assert_eq!(discovery.project_root, PathBuf::from("/work/proj"));
        assert_eq!(discovery.root_display, "packages/server");
        assert_eq!(
            discovery.files.iter().map(|f| f.display.clone()).collect::<Vec<_>>(),
            vec!["AGENTS.md", "packages/CLAUDE.md", "packages/server/AGENTS.local.md"],
        );
        // The file above the marked root is not part of the chain.
        assert!(!discovery.files.iter().any(|f| f.path == Path::new("/work/AGENTS.md")));
    }

    #[test]
    fn base_candidates_precede_local_overlays_in_the_same_directory() {
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.local.md", "local")
            .file("/work/proj/CLAUDE.md", "claude")
            .file("/work/proj/AGENTS.md", "agents");
        let discovery = discover(Path::new("/work/proj"), &config(), &source);
        assert_eq!(
            discovery.files.iter().map(|f| f.display.clone()).collect::<Vec<_>>(),
            vec!["AGENTS.md", "CLAUDE.md", "AGENTS.local.md"],
        );
        assert_eq!(discovery.root_display, ".");
    }

    #[test]
    fn identical_siblings_collapse_on_the_whitespace_trimmed_digest() {
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", "# same\n")
            .file("/work/proj/CLAUDE.md", "  # same  \n\n")
            .file("/work/proj/packages/AGENTS.md", "# different");
        // The chain reaches the `packages/` directory, so its (different) candidate
        // is a real second entry — the point is that the duplicate sibling drops out.
        let discovery = discover(Path::new("/work/proj/packages"), &config(), &source);
        assert_eq!(
            discovery.files.iter().map(|f| f.display.clone()).collect::<Vec<_>>(),
            vec!["AGENTS.md", "packages/AGENTS.md"],
            "the duplicate CLAUDE.md is rendered only once",
        );
    }

    #[test]
    fn the_user_global_file_is_first_and_uses_a_tilde_display() {
        let source = crate::test_support::project()
            .file("/home/u/.config/AGENTS.md", "# personal")
            .file("/work/proj/AGENTS.md", "# project");
        let config = InstructionsConfig { user_home: Some(PathBuf::from("/home/u")), ..InstructionsConfig::default() };
        let discovery = discover(Path::new("/work/proj"), &config, &source);
        assert_eq!(
            discovery.files.iter().map(|f| f.display.clone()).collect::<Vec<_>>(),
            vec!["~/.config/AGENTS.md", "AGENTS.md"],
        );
        assert_eq!(discovery.files[0].scope_key, "~/.config\0AGENTS.md");
    }

    #[test]
    fn empty_and_oversized_files_are_ignored() {
        let source = crate::test_support::project()
            .file("/work/proj/AGENTS.md", "   \n\n")
            .file("/work/proj/CLAUDE.md", &"x".repeat(64));
        let config = config().with_max_bytes(4096);
        let config = InstructionsConfig { max_source_bytes: 32, ..config };
        let discovery = discover(Path::new("/work/proj"), &config, &source);
        assert!(discovery.files.is_empty(), "{:?}", discovery.files);
    }

    #[test]
    fn without_a_marker_the_working_directory_scopes_the_discovery() {
        let source = StubSource::new().dir("/plain/dir").file("/plain/dir/AGENTS.md", "# here").file("/plain/AGENTS.md", "# above");
        let discovery = discover(Path::new("/plain/dir"), &config(), &source);
        assert_eq!(discovery.project_root, PathBuf::from("/plain/dir"));
        assert_eq!(discovery.root_display, ".");
        assert_eq!(discovery.files.len(), 1);
    }

    #[test]
    fn digest_ignores_surrounding_whitespace_and_the_identity_tracks_the_policy() {
        assert_eq!(digest("  # a \n"), digest("# a"));
        assert_ne!(digest("# a"), digest("# b"));
        let source = crate::test_support::project().file("/work/proj/AGENTS.md", "# a");
        let base = discover(Path::new("/work/proj"), &config(), &source).identity(&config());
        let tighter = discover(Path::new("/work/proj"), &config().with_max_bytes(128), &source)
            .identity(&config().with_max_bytes(128));
        assert_ne!(base, tighter, "a budget change invalidates the baseline identity");
    }
}
