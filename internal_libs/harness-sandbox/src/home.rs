//! What a command **keeps from its home** when the sandbox hands it an empty one.
//!
//! The sandbox can cover the host's **home roots** — `/home`, `/root`, and wherever the running user's
//! own home is — with a private, read-only tree (`--empty-home`), so that nothing personal is readable
//! through `~`, `$HOME`, `/home/<anyone>/…`: not the operator's documents, keys, histories or an
//! editor's stored tokens, and not another user's either. A home is nobody's business but its owner's,
//! and a command that runs as one user has no reason to read the trees of the others. That is the whole
//! point, and it has an obvious cost: a **toolchain
//! installed under the home stops existing**, and on a developer's machine that is where the compilers,
//! the language runtimes and their shims live. A sandbox where `node`, `cargo` and `python3` cannot run
//! is not a safer sandbox; it is a broken one.
//!
//! This module is the line between the two. It answers *which directories under the home are the
//! command's tools* — a question the environment itself can answer, because a program is reached
//! through `PATH` — and the wrapper binds exactly those back into the empty tree, read-only. The rule
//! is deliberately about **programs** and never about data:
//!
//! * a `PATH` entry under the home that is a program directory (`bin`, `sbin`, `shims`, `current`);
//! * the toolchain **root** that entry belongs to — the directory the environment names
//!   (`PYENV_ROOT`, `NVM_DIR`, `CARGO_HOME`, `RUSTUP_HOME`, …) or one of the conventional ones
//!   (`.pyenv`, `.nvm`, `.rustup`, `.bun`, `.deno`, `go`, `.gem`, `.local/lib`), found by walking up
//!   from the entry: a shim needs the versions beside it, not only itself;
//! * the toolchain a **symlinked program** belongs to. `~/.local/bin/node -> ~/.toolchain/node/bin/node`
//!   is a real example: the install root is `<root>/bin/<program>`, two levels above the target, and
//!   keeping it is the difference between a working `node` and a symlink into nothing;
//! * and every root the **policy already granted** inside the home (the workspace, a machine's shared
//!   folder, an `allow_read` entry), with the access it was granted. A grant the sandbox then hid would
//!   be a rule about a path nobody can reach, which is how a command that was promised `/tmp` or a
//!   shared folder ends up with `Permission denied`.
//!
//! What is left out is the point: `~/.config` (where an editor keeps its tokens), `~/.local/share`
//! (keyrings), `~/.ssh`, `~/.gitconfig`, `~/.cargo/credentials.toml`, the shell histories and every
//! document are **not** on the list, and a name that is not a program directory never is.

use std::path::{Path, PathBuf};

/// The environment variables that name a toolchain's own root. A machine that installs a runtime under
/// the home usually says where it put it, and that name is the most honest answer to "what is the tree
/// this program belongs to?".
pub const TOOLCHAIN_ROOTS: &[&str] = &[
    "CARGO_HOME",
    "RUSTUP_HOME",
    "PYENV_ROOT",
    "NVM_DIR",
    "GOPATH",
    "GEM_HOME",
    "CONDA_PREFIX",
    "VIRTUAL_ENV",
    "DENO_DIR",
    "BUN_INSTALL",
];

/// The conventional toolchain directories under a home, for the runtimes that do not name themselves
/// in the environment. Program and library trees only: `.local/lib` is a Python user site, and the
/// data directory beside it (`.local/share`, where keyrings live) is deliberately not here.
pub const CONVENTIONAL_ROOTS: &[&str] = &[".rustup", ".pyenv", ".nvm", ".bun", ".deno", "go", ".gem", ".local/lib"];

/// The directory names that hold programs, so a `PATH` entry with one of these names is the command's
/// tools rather than its data.
const PROGRAM_DIRS: &[&str] = &["bin", "sbin", "shims", "current"];

/// The **home roots** this host has: the conventional `/home` (every user's home lives under it) and
/// `/root`, plus the running user's own home when it is somewhere else (`$HOME=/data/home/ana`).
///
/// Only the ones that exist, canonicalized, with a root inside another root dropped: two answers for
/// one tree is one more thing to reason about. This is the list the policy closes to reads
/// ([`harness_sandbox::PathPolicy::private_homes`]) and the list the sandbox covers with an empty tree
/// (`--empty-home`), so both doors name the same trees.
///
/// `$HOME` is included because it is the one home that can be *anywhere*: a deployment may put a
/// user's home outside `/home` entirely, and a person's files are no less theirs for it.
pub fn roots() -> Vec<PathBuf> {
    let mut roots = every_root();
    roots.sort();
    roots.dedup();
    let named = roots.clone();
    roots.retain(|candidate| !named.iter().any(|other| other != candidate && candidate.starts_with(other)));
    roots
}

/// **Every** root that is a home, nesting and all — the list the built-in read rule judges a grant by.
///
/// [`roots`] answers the *mount* question, where one tmpfs over `/home` covers the user's own home
/// inside it and naming both would be redundant. This answers a different one: *is this `allow_read`
/// entry a home, or does it contain one?* — and there `/home/<user>` must count on its own even when
/// `/home` already covers it, because a grant naming it would re-open exactly that person's documents
/// and keys. `$HOME` is here for the same reason it is in [`roots`]: it can be anywhere.
pub fn every_root() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = ["/home", "/root"]
        .iter()
        .map(PathBuf::from)
        .filter(|candidate| candidate.is_dir())
        .filter_map(|candidate| candidate.canonicalize().ok())
        .collect();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|path| path.is_absolute()) {
        if let Ok(home) = home.canonicalize() {
            roots.push(home);
        }
    }
    roots
}

/// One directory to bind back into the empty home, and whether the command may write it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keep {
    /// The path, as the command sees it (which is where it was on the host).
    pub path: PathBuf,
    /// Whether it was granted for writing (a workspace, a shared folder). Everything else is
    /// read-only: a toolchain a command can modify is a toolchain an agent can break.
    pub writable: bool,
}

/// The directories to keep visible inside an otherwise empty home.
///
/// `root` is the directory about to be covered (`/home`, `/root`, or wherever the running user's home
/// is), `user_home` is that user's own home — the base the conventional toolchain names are relative to
/// — `env` is the command's environment (the harness's own, sanitized), and `granted` is every root the
/// policy granted the command with its access. The answer holds only directories that exist, lie under
/// `root`, and are not `root` itself; when one kept directory contains another, only the outer one is
/// returned, because binding it covers the rest.
pub fn keep_from_home(root: &Path, user_home: &Path, env: &[(String, String)], granted: &[(PathBuf, bool)]) -> Vec<Keep> {
    if !root.is_absolute() || !root.is_dir() {
        return Vec::new();
    }
    let home = user_home;
    if !home.is_absolute() {
        return Vec::new();
    }
    // The root has to be **resolved** for the comparisons to mean anything: a `$HOME` written with a
    // `..` in it (or reached through a symlink) is the same tree as its canonical form, and a
    // canonicalized symlink target would never look like it started with the unresolved one.
    let Ok(resolved_home) = root.canonicalize() else {
        return Vec::new();
    };
    /// The path as a command sees it: the resolved path, re-attached under the root it was reached
    /// through, so a bound directory lands where the command's own `PATH` or `~` points.
    fn visible(root: &Path, resolved_home: &Path, resolved: &Path) -> Option<PathBuf> {
        resolved.strip_prefix(resolved_home).ok().map(|rest| root.join(rest))
    }
    let value = |name: &str| -> Option<PathBuf> {
        env.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| PathBuf::from(value))
            .filter(|path| path.is_absolute())
    };
    let under_root = |path: &Path| match path.canonicalize() {
        Ok(resolved) => resolved.starts_with(&resolved_home) && resolved != resolved_home,
        Err(_) => false,
    };

    let mut keeps: Vec<Keep> = Vec::new();
    let keep = |path: PathBuf, writable: bool, keeps: &mut Vec<Keep>| {
        if !path.is_dir() || !under_root(&path) {
            return;
        }
        // Never keep the user's home or an **ancestor** of it. A symlink in a kept `PATH`
        // directory can point at a program whose install root is the home itself (a launcher
        // under `~/some-project/bin`, whose two-level root is `~`); binding that root back
        // would re-expose the whole home — `.ssh`, `.config`, everything the cover exists to
        // hide. A program *under* the home is still kept by its own directory.
        if let (Ok(resolved), Ok(user)) = (path.canonicalize(), user_home.canonicalize()) {
            if user.starts_with(&resolved) {
                return;
            }
        }
        // Bound at the path the command knows — **both spellings of it**. The canonical one is what a
        // command resolves when it walks `~` or a `PATH` entry; the spelling the caller used (a
        // `CARGO_MANIFEST_DIR/../../temp/…`, a `./ws`) is what it resolves when it uses *that* string,
        // and inside an empty tree a `..` spelling needs every component of the spelling to exist. A
        // caller that hands the sandbox `…/harness-bash-tools/../../temp/probe/ws` and then puts the
        // same spelling on `PATH` must find its program, so both are bound, from one source.
        if let Ok(resolved) = path.canonicalize() {
            // Mapped through the **covered root**, not the user's home: what is bound must land at the
            // path the command reaches it by, and that path starts at the root the mount is over.
            if let Some(mapped) = visible(root, &resolved_home, &resolved) {
                keeps.push(Keep { path: mapped, writable });
            }
        }
        if path != path.canonicalize().unwrap_or_else(|_| path.clone()) && path.starts_with(root) {
            keeps.push(Keep { path: path.clone(), writable });
        }
    };

    // What the policy granted: the workspace, a shared folder, an explicit read grant.
    for (path, writable) in granted {
        keep(path.clone(), *writable, &mut keeps);
    }

    // The toolchain roots the environment names, and the conventional ones under the **user's own**
    // home (another user's `.pyenv` is kept only when that user's `PATH` names it, below).
    let mut roots: Vec<PathBuf> = TOOLCHAIN_ROOTS.iter().filter_map(|name| value(name)).collect();
    roots.extend(CONVENTIONAL_ROOTS.iter().map(|name| home.join(name)));
    for toolchain in &roots {
        keep(toolchain.clone(), false, &mut keeps);
    }

    // The program directories `PATH` points at, plus the root each one belongs to, plus the toolchain
    // a program inside it is a symlink into.
    let path_value = value("PATH").unwrap_or_default();
    for entry in std::env::split_paths(&path_value) {
        if !under_root(&entry) || !entry.is_dir() {
            continue;
        }
        let is_programs = entry
            .file_name()
            .map(|name| PROGRAM_DIRS.contains(&name.to_string_lossy().as_ref()))
            .unwrap_or(false);
        if !is_programs {
            continue;
        }
        // The root above it: `<root>/bin`, `<root>/shims`, `<root>/versions/<v>/bin`.
        for ancestor in entry.ancestors().skip(1).take_while(|path| under_root(path)) {
            let named = ancestor
                .file_name()
                .map(|name| {
                    let name = name.to_string_lossy();
                    CONVENTIONAL_ROOTS.iter().any(|root| root.ends_with(name.as_ref()))
                        || TOOLCHAIN_ROOTS.iter().any(|variable| value(variable).as_deref() == Some(ancestor))
                })
                .unwrap_or(false);
            if named {
                keep(ancestor.to_path_buf(), false, &mut keeps);
                break;
            }
        }
        // A program that stands for an install elsewhere in the home: `<root>/bin/<program>`.
        if let Ok(entries) = std::fs::read_dir(&entry) {
            for program in entries.flatten().take(256) {
                let program = program.path();
                if program.symlink_metadata().map(|meta| meta.file_type().is_symlink()).unwrap_or(false) {
                    if let Ok(target) = std::fs::canonicalize(&program) {
                        if let Some(root) = target.parent().and_then(Path::parent) {
                            keep(root.to_path_buf(), false, &mut keeps);
                        }
                    }
                }
            }
        }
        keep(entry, false, &mut keeps);
    }

    // One keep per tree: an outer directory covers everything inside it, and a short list is a list a
    // person can read in a log or a test.
    keeps.sort_by_key(|entry| entry.path.as_os_str().len());
    let mut kept: Vec<Keep> = Vec::new();
    for candidate in keeps {
        let covered = kept.iter().any(|outer| candidate.path.starts_with(&outer.path));
        // A writable grant is never swallowed: the workspace is usually inside nothing else, but a
        // shared folder inside a kept root keeps its own access.
        if !covered || candidate.writable {
            kept.retain(|outer| candidate.writable || !outer.path.starts_with(&candidate.path));
            kept.push(candidate);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch home under the project's `temp/` (AGENTS.md rules 1–2).
    fn scratch(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../temp/home-keep-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch home");
        // Canonical: the *spelling* of a path is the subject of one test of its own, and every other
        // test wants the plain case (`CARGO_MANIFEST_DIR/../../temp/…` is a path with `..` in it).
        root.canonicalize().expect("a real path")
    }

    fn dir(path: &Path) {
        std::fs::create_dir_all(path).expect("a directory");
    }

    #[test]
    fn a_program_directory_on_the_path_is_kept_with_the_toolchain_it_belongs_to() {
        let home = scratch("path");
        dir(&home.join(".pyenv/shims"));
        dir(&home.join(".pyenv/versions/3.11.9/bin"));
        dir(&home.join(".local/share/keyrings"));
        dir(&home.join(".ssh"));
        std::fs::write(home.join(".ssh/id_ed25519"), b"a private key").unwrap();

        let env = vec![
            ("PATH".to_string(), format!("{}/.pyenv/shims:/usr/bin", home.display())),
            ("PYENV_ROOT".to_string(), home.join(".pyenv").display().to_string()),
        ];
        let kept = keep_from_home(&home, &home, &env, &[]);
        let paths: Vec<&Path> = kept.iter().map(|entry| entry.path.as_path()).collect();
        // The **root**, once: binding `.pyenv` covers the shims inside it, which is why the list is
        // one entry and not two.
        assert_eq!(paths, vec![home.join(".pyenv").as_path()], "{paths:?}");
        // Nothing else: the keyring, the keys and the data directory are not programs.
        assert!(!paths.iter().any(|path| path.ends_with("share")), "{paths:?}");
        assert!(kept.iter().all(|entry| !entry.writable), "a toolchain is read-only");
    }

    #[test]
    fn a_program_that_is_a_symlink_names_the_toolchain_it_stands_for() {
        let home = scratch("symlink");
        dir(&home.join(".local/bin"));
        dir(&home.join(".toolchain/node/bin"));
        std::fs::write(home.join(".toolchain/node/bin/node"), b"#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(home.join(".toolchain/node/bin/node"), home.join(".local/bin/node")).unwrap();
        dir(&home.join(".local/share/keyrings"));

        let env = vec![("PATH".to_string(), home.join(".local/bin").display().to_string())];
        let kept = keep_from_home(&home, &home, &env, &[]);
        let paths: Vec<&Path> = kept.iter().map(|entry| entry.path.as_path()).collect();
        assert!(paths.contains(&home.join(".local/bin").as_path()));
        assert!(
            paths.contains(&home.join(".toolchain/node").as_path()),
            "the install root the symlink stands for: {paths:?}"
        );
        assert!(!paths.iter().any(|path| path.ends_with("share")), "never a data directory: {paths:?}");
    }

    #[test]
    fn an_install_root_that_is_an_ancestor_of_the_home_is_never_kept() {
        let root = scratch("ancestor");
        let home = root.join("home");
        dir(&home.join("bin"));
        dir(&root.join("bin"));
        std::fs::write(root.join("bin/tool"), b"#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(root.join("bin/tool"), home.join("bin/tool")).unwrap();

        let env = vec![("PATH".to_string(), home.join("bin").display().to_string())];
        let kept = keep_from_home(&root, &home, &env, &[]);
        assert!(
            kept.iter().all(|entry| entry.path != root),
            "the home's ancestor must not be kept: {kept:?}"
        );
        assert!(
            kept.iter().any(|entry| entry.path == home.join("bin")),
            "the program directory itself is still kept: {kept:?}"
        );
    }

    #[test]
    fn a_grant_inside_the_home_is_kept_with_its_access() {
        let home = scratch("granted");
        let workspace = home.join("projects/rust-harness");
        dir(&workspace);
        dir(&home.join(".ssh"));

        let granted = vec![(workspace.clone(), true), (home.join(".ssh"), false)];
        let kept = keep_from_home(&home, &home, &[], &granted);
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().any(|entry| entry.path == workspace && entry.writable));
        // A grant the operator made is honoured even when its name is not a program directory — the
        // rule is about what the sandbox *invents*, and a grant is the opposite of that.
        assert!(kept.iter().any(|entry| entry.path == home.join(".ssh") && !entry.writable));
    }

    #[test]
    fn an_outer_keep_covers_the_ones_inside_it_and_the_home_itself_is_never_kept() {
        let home = scratch("nested");
        dir(&home.join(".pyenv/shims"));
        let env = vec![
            ("PYENV_ROOT".to_string(), home.join(".pyenv").display().to_string()),
            ("PATH".to_string(), format!("{}:{}", home.join(".pyenv/shims").display(), home.display())),
        ];
        let kept = keep_from_home(&home, &home, &env, &[(home.clone(), true)]);
        assert_eq!(kept.len(), 1, "the root covers the shims: {kept:?}");
        assert_eq!(kept[0].path, home.join(".pyenv"));
        assert!(!kept[0].writable, "the home itself is never kept, and the root keeps its own access");
    }

    #[test]
    fn another_users_home_is_covered_like_the_operators() {
        // The root is `/home` and the operator's home is one directory inside it: the *other* user's
        // home is a sibling, and nothing in the environment names a program in it — so nothing of it is
        // kept, while the operator's toolchain (which `PATH` does name) is.
        let root = scratch("roots");
        let mine = root.join("operator");
        let theirs = root.join("someone-else");
        dir(&mine.join(".pyenv/shims"));
        dir(&theirs.join(".ssh"));
        std::fs::write(theirs.join(".ssh/id_rsa"), b"not my key").unwrap();
        dir(&theirs.join(".config"));

        let env = vec![("PATH".to_string(), mine.join(".pyenv/shims").display().to_string())];
        let kept = keep_from_home(&root, &mine, &env, &[]);
        let paths: Vec<&Path> = kept.iter().map(|entry| entry.path.as_path()).collect();
        assert!(paths.contains(&mine.join(".pyenv").as_path()), "the operator's toolchain stays: {paths:?}");
        assert!(
            !paths.iter().any(|path| path.starts_with(&theirs)),
            "another user's home is not the operator's to keep: {paths:?}"
        );
        // …and if that user's home *is* where the command's compiler lives, it is kept as a program —
        // the rule is about programs, not about whose they are.
        dir(&theirs.join("bin"));
        let env = vec![("PATH".to_string(), theirs.join("bin").display().to_string())];
        let kept = keep_from_home(&root, &mine, &env, &[]);
        let paths: Vec<&Path> = kept.iter().map(|entry| entry.path.as_path()).collect();
        assert!(paths.contains(&theirs.join("bin").as_path()), "{paths:?}");
        assert!(!paths.iter().any(|path| path.ends_with(".ssh")), "{paths:?}");
    }

    #[test]
    fn a_path_written_with_a_dot_dot_is_kept_at_both_spellings() {
        // The caller's own spelling matters: a `PATH` entry written as `…/harness-bash-tools/../../temp/…`
        // is what the command will look up, and inside an empty tree that spelling needs every
        // component of it to exist. The rule keeps the tree at the path the caller used *and* at the
        // canonical one (where `~` and a `PATH` entry without `..` land), from one source.
        let root = scratch("spellings");
        let plain = root.join("bin");
        dir(&plain);
        let written = root.join("../").join(root.file_name().expect("a name")).join("bin");
        assert_ne!(written, plain, "the fixture really is the long way round: {written:?}");

        let env = vec![("PATH".to_string(), written.display().to_string())];
        let kept = keep_from_home(&root, &root, &env, &[]);
        let paths: Vec<&Path> = kept.iter().map(|entry| entry.path.as_path()).collect();
        assert!(paths.contains(&plain.as_path()), "the canonical spelling: {paths:?}");
        assert!(paths.contains(&written.as_path()), "and the one the caller wrote: {paths:?}");
    }

    #[test]
    fn a_path_outside_the_home_is_left_alone() {
        let home = scratch("outside");
        let env = vec![("PATH".to_string(), "/usr/local/bin:/usr/bin".to_string())];
        assert!(keep_from_home(&home, &home, &env, &[]).is_empty());
        // …and a home that does not exist answers nothing rather than failing a command.
        assert!(keep_from_home(Path::new("/nonexistent-home-xyz"), Path::new("/nonexistent-home-xyz"), &env, &[]).is_empty());
    }
}
