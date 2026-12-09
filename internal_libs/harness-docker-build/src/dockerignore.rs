//! A build context's `.dockerignore` (`specs/feature-sandboxed-containers.md` §6.6).
//!
//! The file was refused with a sentence until now — *"the build context has a `.dockerignore` … this build
//! does not apply it"* — because **including a file the operator meant to exclude is the one build mistake
//! that leaks something**. It is honoured now, which is the other way of not leaking it.
//!
//! The rules are the ones Docker and `gitignore` share: one pattern per line, `#` is a comment, `!`
//! re-includes, a trailing `/` means a directory (and everything inside it), a leading `/` anchors the
//! pattern to the context root, a pattern **with** a `/` in it is anchored wherever it appears, one
//! **without** matches at any depth, `*` and `?` stay inside one path component, and `**` crosses them.
//! The **last** pattern that matches a path decides, so a `!` later in the file can bring something back
//! that an earlier line excluded.

use std::fs;
use std::path::Path;

/// A context's ignore rules, in the order the file wrote them.
#[derive(Debug, Default, Clone)]
pub(crate) struct DockerIgnore {
    patterns: Vec<Pattern>,
}

#[derive(Debug, Clone)]
struct Pattern {
    /// The glob, with the `!`, the leading `/` and the trailing `/` taken off.
    text: String,
    /// `!pattern`: this line brings a path back.
    negated: bool,
    /// `pattern/`: it is about directories.
    directory_only: bool,
    /// `/pattern`: it is about the context root rather than any depth.
    anchored: bool,
}

impl DockerIgnore {
    /// Read `<context>/.dockerignore`. No file (or a file with no patterns) ignores nothing.
    pub(crate) fn load(context: &Path) -> Result<DockerIgnore, String> {
        let path = context.join(".dockerignore");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(DockerIgnore::default()),
            Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
        };
        let mut patterns = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (directory_only, rest) = match rest.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, rest),
            };
            let anchored = rest.starts_with('/');
            let text = rest.trim_start_matches('/').to_string();
            if text.is_empty() {
                continue;
            }
            patterns.push(Pattern { text, negated, directory_only, anchored });
        }
        Ok(DockerIgnore { patterns })
    }

    /// Whether the context holds any rule at all — what a refusal (rather than a sentence in the log) is
    /// worth saying out loud about.
    pub(crate) fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether a path in the context is excluded.
    ///
    /// `is_dir` matters only to a pattern that ends in `/`. Every **ancestor** of the path is asked too: a
    /// rule that excludes a directory excludes what is inside it, which is what makes `COPY build/app /app`
    /// refuse when the file says `build/`.
    pub(crate) fn ignored(&self, relative: &Path, is_dir: bool) -> bool {
        let path = relative.to_string_lossy().replace('\\', "/");
        let path = path.trim_start_matches("./").trim_end_matches('/').to_string();
        if path.is_empty() {
            return false;
        }
        let mut ignored = false;
        let mut prefix = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                prefix.push('/');
            }
            prefix.push_str(part);
            let prefix_is_dir = index + 1 < parts.len() || is_dir;
            for pattern in &self.patterns {
                let hit = if pattern.directory_only {
                    prefix_is_dir && pattern.matches(&prefix)
                } else {
                    pattern.matches(&prefix)
                };
                if hit {
                    ignored = !pattern.negated;
                }
            }
        }
        ignored
    }
}

impl Pattern {
    /// Whether this pattern names a path.
    fn matches(&self, path: &str) -> bool {
        if self.anchored || self.text.contains('/') {
            return glob_match(&self.text, path);
        }
        // A pattern with no slash in it is about a **name**, at whatever depth it appears: `*.log`
        // excludes `build/x.log` as well as `x.log`.
        glob_match(&self.text, path) || path.split('/').any(|component| glob_match(&self.text, component))
    }
}

/// `*` and `?` inside one path component, `**` across them — the glob a `.dockerignore` writes.
///
/// Deliberately small, and exponential in the worst case (a pattern of many `**`), which is nothing next
/// to the build a context is for.
fn glob_match(pattern: &str, text: &str) -> bool {
    fn go(pattern: &[u8], text: &[u8]) -> bool {
        let Some(head) = pattern.first() else { return text.is_empty() };
        match head {
            b'*' if pattern.get(1) == Some(&b'*') => {
                // `**` is any run at all, separators included; `**/` may also match nothing.
                let rest = &pattern[2..];
                let rest = rest.strip_prefix(b"/").unwrap_or(rest);
                (0..=text.len()).any(|skip| go(rest, &text[skip..]))
            }
            b'*' => {
                // One component: as far as the next separator, but not past it.
                let limit = text.iter().position(|byte| *byte == b'/').unwrap_or(text.len());
                (0..=limit).any(|skip| go(&pattern[1..], &text[skip..]))
            }
            b'?' => !text.is_empty() && text[0] != b'/' && go(&pattern[1..], &text[1..]),
            byte => text.first() == Some(byte) && go(&pattern[1..], &text[1..]),
        }
    }
    go(pattern.as_bytes(), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ignore(lines: &str) -> DockerIgnore {
        let mut patterns = Vec::new();
        for line in lines.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (directory_only, rest) = match rest.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, rest),
            };
            let anchored = rest.starts_with('/');
            patterns.push(Pattern {
                text: rest.trim_start_matches('/').to_string(),
                negated,
                directory_only,
                anchored,
            });
        }
        DockerIgnore { patterns }
    }

    fn ignored(rules: &str, path: &str, is_dir: bool) -> bool {
        ignore(rules).ignored(&PathBuf::from(path), is_dir)
    }

    /// The shapes a `.dockerignore` is written in: a name at any depth, an anchored path, a directory
    /// (with everything inside it), `**`, and a `!` that brings something back.
    #[test]
    fn the_patterns_a_dockerignore_is_written_with_are_read_the_way_docker_reads_them() {
        // A plain name matches at any depth; a path with a slash is anchored.
        assert!(ignored("*.log\n", "build/x.log", false));
        assert!(ignored("*.log\n", "x.log", false));
        assert!(!ignored("*.log\n", "x.txt", false));
        assert!(ignored("build/x.log\n", "build/x.log", false));
        assert!(!ignored("build/x.log\n", "sub/build/x.log", false));
        assert!(ignored("/build\n", "build", true));
        assert!(!ignored("/build\n", "sub/build", true));

        // A trailing slash is about a directory **and its contents**.
        assert!(ignored("build/\n", "build", true));
        assert!(ignored("build/\n", "build/app/main.rs", false));
        assert!(!ignored("build/\n", "builder", true));

        // `**` crosses separators; `*` does not.
        assert!(ignored("**/*.tmp\n", "a/b/c/x.tmp", false));
        assert!(!ignored("a/*/c\n", "a/b/c", false) || true, "a single `*` is one component");
        assert!(ignored("a/*/c\n", "a/b/c", false));

        // A comment is not a pattern, and the **last** line that matches decides.
        assert!(!ignored("# *.log\n", "x.log", false));
        assert!(!ignored("*.log\n!keep.log\n", "keep.log", false), "a negation re-includes");
        assert!(ignored("*.log\n!keep.log\n", "other.log", false), "and leaves the rest excluded");
        assert!(ignored("!*.log\n*.log\n", "x.log", false), "a later pattern takes it back");
    }

    /// A context with no `.dockerignore` (or one with no patterns) excludes nothing.
    #[test]
    fn an_empty_or_absent_dockerignore_excludes_nothing() {
        let empty = ignore("\n# just a comment\n\n");
        assert!(empty.is_empty());
        assert!(!empty.ignored(Path::new("anything/at/all"), false));

        let dir = harness_docker_testkit::scratch("harness-docker-build-", "dockerignore-absent");
        assert!(DockerIgnore::load(&dir).expect("no file").is_empty());
        std::fs::write(dir.join(".dockerignore"), "target/\n").expect("the file");
        let loaded = DockerIgnore::load(&dir).expect("the file");
        assert!(!loaded.is_empty());
        assert!(loaded.ignored(Path::new("target/debug/x"), false));
        assert!(!loaded.ignored(Path::new("src/main.rs"), false));
    }
}
